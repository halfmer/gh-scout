use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::{GitHubProvider, SearchError, SearchPage, SCHEMA_VERSION};

/// 周榜统计口径。所有数据均来自 GitHub 官方 Search API 的真实返回字段。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WeeklyMode {
    /// 近 7 天创建且获得关注的新项目（created:>=最近第 7 天）。
    #[default]
    NewThisWeek,
    /// 近 7 天仍有提交的高星活跃项目（pushed:>=最近第 7 天）。
    ActiveThisWeek,
    /// 本地 Star 快照差值榜：对比本地记录的基准 Star 与最新 Star，满 5～21 天窗口才给出真实净增。
    PeriodStars,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WeeklyRequest {
    pub mode: WeeklyMode,
    pub category: String,
    pub language: Option<String>,
    pub min_stars: Option<u64>,
    pub limit: usize,
    pub force_refresh: bool,
}

impl Default for WeeklyRequest {
    fn default() -> Self {
        Self {
            mode: WeeklyMode::NewThisWeek,
            category: "all".to_owned(),
            language: None,
            min_stars: None,
            limit: 25,
            force_refresh: false,
        }
    }
}

impl WeeklyRequest {
    pub fn validate(&self) -> Result<(), SearchError> {
        if !(1..=50).contains(&self.limit) {
            return Err(SearchError::InvalidInput(
                "周榜 limit 必须在 1 到 50 之间".to_owned(),
            ));
        }
        if category_preset(&self.category).is_none() {
            return Err(SearchError::InvalidInput(format!(
                "未知周榜分类：{}（可选 all、llm、ai_agent、rust、fpga、devtools、python、web）",
                self.category
            )));
        }
        if let Some(language) = &self.language {
            if !language.is_empty()
                && (!language
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '.' | '_' | '-'))
                    || language.chars().count() > 50)
            {
                return Err(SearchError::InvalidInput(
                    "language 包含非法字符".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

struct CategoryPreset {
    id: &'static str,
    label: &'static str,
    keywords: Option<&'static str>,
    default_language: Option<&'static str>,
}

fn category_preset(id: &str) -> Option<CategoryPreset> {
    let preset = match id {
        "all" => CategoryPreset {
            id: "all",
            label: "综合精选",
            keywords: None,
            default_language: None,
        },
        "llm" => CategoryPreset {
            id: "llm",
            label: "大模型 / LLM",
            keywords: Some("LLM"),
            default_language: None,
        },
        "ai_agent" => CategoryPreset {
            id: "ai_agent",
            label: "AI Agent",
            keywords: Some("\"AI agent\""),
            default_language: None,
        },
        "rust" => CategoryPreset {
            id: "rust",
            label: "Rust 生态",
            keywords: None,
            default_language: Some("Rust"),
        },
        "fpga" => CategoryPreset {
            id: "fpga",
            label: "FPGA / 硬件",
            keywords: Some("FPGA"),
            default_language: None,
        },
        "devtools" => CategoryPreset {
            id: "devtools",
            label: "开发工具",
            keywords: Some("topic:cli"),
            default_language: None,
        },
        "python" => CategoryPreset {
            id: "python",
            label: "Python 生态",
            keywords: None,
            default_language: Some("Python"),
        },
        "web" => CategoryPreset {
            id: "web",
            label: "Web 与前端",
            keywords: Some("topic:web"),
            default_language: None,
        },
        _ => return None,
    };
    Some(preset)
}

#[derive(Debug, Clone, Serialize)]
pub struct NamedCount {
    pub label: String,
    pub value: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WeeklyItem {
    pub rank: usize,
    pub full_name: String,
    pub html_url: String,
    pub description: Option<String>,
    pub stars: u64,
    pub forks: u64,
    pub language: Option<String>,
    pub pushed_at: Option<DateTime<Utc>>,
    pub license: Option<String>,
    pub topics: Vec<String>,
    pub highlights: Vec<String>,
    /// 本地快照对比得到的真实期间净增 Star（仅在有真实历史基准快照时填充，绝不估算）。
    pub period_star_delta: Option<i64>,
}

/// 本地快照期间净增 Star 榜单中的单个项目。
#[derive(Debug, Clone, Serialize)]
pub struct StarDeltaItem {
    pub full_name: String,
    pub html_url: String,
    pub start_stars: u64,
    pub end_stars: u64,
    pub delta_stars: i64,
}

/// 本地快照对比的真实区间统计摘要。
#[derive(Debug, Clone, Serialize)]
pub struct StarDeltaSummary {
    pub baseline_at: String,
    pub window_days: f64,
    pub tracked_count: usize,
    pub positive_count: usize,
    pub new_untracked_count: usize,
    pub top_gainers: Vec<StarDeltaItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WeeklyStats {
    pub repo_count: usize,
    pub total_stars: u64,
    pub avg_stars: u64,
    pub median_stars: u64,
    pub total_forks: u64,
    pub license_ratio: f64,
    pub active_7d_ratio: f64,
    pub languages: Vec<NamedCount>,
    pub star_buckets: Vec<NamedCount>,
    pub top_topics: Vec<NamedCount>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WeeklyReport {
    pub schema_version: String,
    pub generated_at: String,
    pub mode: WeeklyMode,
    pub mode_label: String,
    pub category: String,
    pub category_label: String,
    pub data_scope: String,
    pub reference_note: String,
    pub query_basis: Vec<String>,
    pub cached: bool,
    pub warnings: Vec<String>,
    pub items: Vec<WeeklyItem>,
    pub stats: WeeklyStats,
    pub markdown: String,
    /// 本地 Star 快照计算出的真实期间净增摘要（满 5～21 天窗口且有历史基准时才有值）。
    pub star_delta: Option<StarDeltaSummary>,
    /// 本地快照状态或进度说明（如实告知当前快照年龄、为何暂无净增榜等）。
    pub star_snapshot_note: Option<String>,
}

pub const REFERENCE_NOTE: &str =
    "形态参考 GitHub Trending（github.com/trending）、HelloGitHub（521xueweihan/HelloGitHub）、best-of 系列（ml-tooling/best-of-python 等）与 Upstar 周榜的统计卡片、分类榜单与周报导出设计。GitHub 官方 REST Search API 不提供“单周新增 Star”字段，因此本榜只使用 API 真实字段，绝不估算或伪造周增 Star。";

/// 调用 GitHub Search API 拉取周榜数据并计算统计指标（最多 2 次 API 请求）。
pub async fn fetch_weekly(
    provider: &dyn GitHubProvider,
    request: &WeeklyRequest,
    now: DateTime<Utc>,
) -> Result<WeeklyReport, SearchError> {
    request.validate()?;
    let preset = category_preset(&request.category).expect("validated category");
    let since_date = (now - Duration::days(7)).date_naive().format("%Y-%m-%d");
    let (mode_label, date_qualifier, default_min_stars, mode_note) = match request.mode {
        WeeklyMode::NewThisWeek => (
            "近 7 天新星榜",
            format!("created:>={since_date}"),
            20,
            format!("仅收录 {since_date} 之后创建、累计 Star 达到阈值的新仓库，按累计 Star 排序；Star 数为其创建以来的真实总 Star，不代表全部来自最近一周之外的其他时期"),
        ),
        WeeklyMode::ActiveThisWeek => (
            "近 7 天活跃热门榜",
            format!("pushed:>={since_date}"),
            100,
            format!("收录 {since_date} 之后仍有代码提交、且总 Star 达到阈值的热门仓库，按累计 Star 排序（非单周 Star 增量榜）"),
        ),
        WeeklyMode::PeriodStars => (
            "期间净增 Star 榜",
            format!("pushed:>={since_date}"),
            50,
            format!("候选池取自 {since_date} 之后仍活跃的仓库；在开启本地快照并有满窗口期历史基准时按真实 Star 差值排序，快照不足时按累计 Star 展示并明确提示"),
        ),
    };

    let min_stars = request.min_stars.unwrap_or(default_min_stars);
    let language = request
        .language
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| preset.default_language.map(str::to_owned));

    let mut parts = Vec::new();
    if let Some(keywords) = preset.keywords {
        parts.push(keywords.to_owned());
    }
    parts.push(date_qualifier);
    parts.push(format!("stars:>={min_stars}"));
    if let Some(language) = &language {
        parts.push(format!("language:{language}"));
    }
    parts.push("archived:false".to_owned());
    parts.push("fork:false".to_owned());
    let base_query = parts.join(" ");

    let target = request.limit;
    let per_page = target.min(30) as u8;
    let mut seen = std::collections::HashSet::new();
    let mut raw_items = Vec::new();
    let mut warnings = Vec::new();
    let mut incomplete_results = false;
    let mut pages_fetched = 0u32;

    for page_number in 1..=2u32 {
        let page: SearchPage = provider
            .search_repositories_with_sort(&base_query, page_number, per_page, Some("stars"))
            .await?;
        pages_fetched = page_number;
        if page.incomplete_results {
            incomplete_results = true;
        }
        let page_len = page.items.len();
        let total_count = page.total_count as usize;
        for repo in page.items {
            if seen.insert(repo.id) {
                raw_items.push(repo);
            }
        }
        if raw_items.len() >= target
            || page_len < per_page as usize
            || page_number as usize * per_page as usize >= total_count
        {
            break;
        }
    }

    if incomplete_results {
        warnings.push(
            "GitHub 标记本次搜索 incomplete_results，榜单结果可能不完整，可稍后刷新重试".to_owned(),
        );
    }

    raw_items.retain(|repo| {
        repo.stars >= min_stars
            && !repo.archived
            && !repo.fork
            && language.as_deref().is_none_or(|required| {
                repo.language
                    .as_deref()
                    .is_some_and(|actual| actual.eq_ignore_ascii_case(required))
            })
    });
    raw_items.sort_by(|left, right| {
        right
            .stars
            .cmp(&left.stars)
            .then_with(|| left.full_name.cmp(&right.full_name))
    });
    raw_items.truncate(target);

    let items: Vec<WeeklyItem> = raw_items
        .into_iter()
        .enumerate()
        .map(|(index, repo)| {
            let mut highlights = Vec::new();
            if request.mode == WeeklyMode::NewThisWeek {
                highlights.push("近 7 天新创建".to_owned());
            }
            if let Some(pushed) = repo.pushed_at {
                if (now - pushed).num_days() <= 7 {
                    highlights.push("近 7 天有提交".to_owned());
                }
            }
            if repo.forks.saturating_mul(10) >= repo.stars && repo.stars >= 50 {
                highlights.push("Fork/Star 比例较高".to_owned());
            }
            WeeklyItem {
                rank: index + 1,
                full_name: repo.full_name,
                html_url: repo.html_url,
                description: repo.description,
                stars: repo.stars,
                forks: repo.forks,
                language: repo.language,
                pushed_at: repo.pushed_at,
                license: repo.license,
                topics: repo.topics,
                highlights,
                period_star_delta: None,
            }
        })
        .collect();

    let stats = compute_stats(&items, now);
    let data_scope = format!(
        "{mode_label}（{mode_note}）。查询窗口 {since_date} 至 {}，共请求 {pages_fetched} 页，最低 Star 阈值 {min_stars}。",
        now.date_naive()
    );
    let mut report = WeeklyReport {
        schema_version: SCHEMA_VERSION.to_owned(),
        generated_at: now.to_rfc3339(),
        mode: request.mode,
        mode_label: mode_label.to_owned(),
        category: preset.id.to_owned(),
        category_label: preset.label.to_owned(),
        data_scope,
        reference_note: REFERENCE_NOTE.to_owned(),
        query_basis: vec![base_query],
        cached: false,
        warnings,
        items,
        stats,
        markdown: String::new(),
        star_delta: None,
        star_snapshot_note: None,
    };
    report.markdown = to_markdown(&report);
    Ok(report)
}

pub(crate) fn compute_stats(items: &[WeeklyItem], now: DateTime<Utc>) -> WeeklyStats {
    let repo_count = items.len();
    let mut stars_sorted: Vec<u64> = items.iter().map(|item| item.stars).collect();
    stars_sorted.sort_unstable();
    let total_stars: u64 = stars_sorted.iter().sum();
    let avg_stars = if repo_count == 0 {
        0
    } else {
        total_stars / repo_count as u64
    };
    let median_stars = if repo_count == 0 {
        0
    } else if repo_count % 2 == 1 {
        stars_sorted[repo_count / 2]
    } else {
        (stars_sorted[repo_count / 2 - 1] + stars_sorted[repo_count / 2]) / 2
    };
    let total_forks: u64 = items.iter().map(|item| item.forks).sum();
    let with_license = items.iter().filter(|item| item.license.is_some()).count();
    let active_7d = items
        .iter()
        .filter(|item| {
            item.pushed_at
                .is_some_and(|pushed| (now - pushed).num_days() <= 7)
        })
        .count();

    let mut lang_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut topic_counts: BTreeMap<String, u64> = BTreeMap::new();
    for item in items {
        let lang = item.language.clone().unwrap_or_else(|| "未标注".to_owned());
        *lang_counts.entry(lang).or_insert(0) += 1;
        for topic in &item.topics {
            *topic_counts.entry(topic.clone()).or_insert(0) += 1;
        }
    }

    let mut languages: Vec<NamedCount> = lang_counts
        .into_iter()
        .map(|(label, value)| NamedCount { label, value })
        .collect();
    languages.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.label.cmp(&b.label)));
    languages.truncate(8);

    let mut top_topics: Vec<NamedCount> = topic_counts
        .into_iter()
        .map(|(label, value)| NamedCount { label, value })
        .collect();
    top_topics.sort_by(|a, b| b.value.cmp(&a.value).then_with(|| a.label.cmp(&b.label)));
    top_topics.truncate(12);

    let bucket_defs = [
        ("<100", 0u64, 99u64),
        ("100-499", 100, 499),
        ("500-999", 500, 999),
        ("1k-4.9k", 1000, 4999),
        ("5k-9.9k", 5000, 9999),
        ("≥10k", 10000, u64::MAX),
    ];
    let star_buckets = bucket_defs
        .iter()
        .map(|(label, min, max)| NamedCount {
            label: (*label).to_owned(),
            value: items
                .iter()
                .filter(|item| item.stars >= *min && item.stars <= *max)
                .count() as u64,
        })
        .collect();

    WeeklyStats {
        repo_count,
        total_stars,
        avg_stars,
        median_stars,
        total_forks,
        license_ratio: if repo_count == 0 {
            0.0
        } else {
            with_license as f64 / repo_count as f64
        },
        active_7d_ratio: if repo_count == 0 {
            0.0
        } else {
            active_7d as f64 / repo_count as f64
        },
        languages,
        star_buckets,
        top_topics,
    }
}

pub fn to_markdown(report: &WeeklyReport) -> String {
    let mut lines = vec![
        format!(
            "# GitHub 每周开源项目精选 · {} · {}",
            report.category_label, report.mode_label
        ),
        String::new(),
        format!("> 生成时间：{}", report.generated_at),
        format!("> 数据口径：{}", report.data_scope),
        String::new(),
        "## 概览指标".to_owned(),
        String::new(),
        format!(
            "- 收录项目：{} 个；累计 Star：{}；平均 Star：{}；中位数 Star：{}",
            report.stats.repo_count,
            report.stats.total_stars,
            report.stats.avg_stars,
            report.stats.median_stars
        ),
        format!(
            "- License 完备率：{:.1}%；近 7 天有提交占比：{:.1}%",
            report.stats.license_ratio * 100.0,
            report.stats.active_7d_ratio * 100.0
        ),
        String::new(),
        "## 榜单明细".to_owned(),
        String::new(),
        "| 排名 | 仓库 | 简介 | Star | 语言 | License |".to_owned(),
        "| --- | --- | --- | --- | --- | --- |".to_owned(),
    ];
    for item in &report.items {
        let desc = item
            .description
            .as_deref()
            .unwrap_or("-")
            .replace('|', "/")
            .replace('\n', " ");
        let short_desc: String = desc.chars().take(80).collect();
        lines.push(format!(
            "| {} | [{}]({}) | {} | {} | {} | {} |",
            item.rank,
            item.full_name,
            item.html_url,
            short_desc,
            item.stars,
            item.language.as_deref().unwrap_or("-"),
            item.license.as_deref().unwrap_or("-")
        ));
    }
    lines.push(String::new());
    if let Some(delta) = &report.star_delta {
        lines.push("## 本地快照期间净增 Star 对比".to_owned());
        lines.push(String::new());
        lines.push(format!(
            "- 基准时间：{}；对比窗口：{:.1} 天；可比仓库数：{}；净增为正数：{} 个",
            delta.baseline_at, delta.window_days, delta.tracked_count, delta.positive_count
        ));
        lines.push(String::new());
        if delta.top_gainers.is_empty() {
            lines.push("窗口内可比仓库暂无净增 Star 记录。".to_owned());
        } else {
            lines.push("| 排名 | 仓库 | 基准 Star | 最新 Star | 净增 Star |".to_owned());
            lines.push("| --- | --- | --- | --- | --- |".to_owned());
            for (index, item) in delta.top_gainers.iter().enumerate() {
                lines.push(format!(
                    "| {} | [{}]({}) | {} | {} | {:+} |",
                    index + 1,
                    item.full_name,
                    item.html_url,
                    item.start_stars,
                    item.end_stars,
                    item.delta_stars
                ));
            }
        }
        lines.push(String::new());
    }
    lines.push(format!("说明：{}", report.reference_note));
    lines.push(
        "提醒：Star 高不代表一定适合你的需求，使用前请人工核对代码质量、License 与维护状态。"
            .to_owned(),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use super::*;
    use crate::Repository;

    type QueryLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

    struct WeeklyMock {
        queries: QueryLog,
    }

    #[async_trait]
    impl GitHubProvider for WeeklyMock {
        async fn search_repositories(
            &self,
            query: &str,
            _page: u32,
            _per_page: u8,
        ) -> Result<SearchPage, SearchError> {
            self.search_repositories_with_sort(query, 1, 30, None).await
        }

        async fn search_repositories_with_sort(
            &self,
            query: &str,
            _page: u32,
            _per_page: u8,
            sort: Option<&str>,
        ) -> Result<SearchPage, SearchError> {
            self.queries
                .lock()
                .expect("queries")
                .push((query.to_owned(), sort.map(str::to_owned)));
            let now = Utc::now();
            Ok(SearchPage {
                total_count: 2,
                incomplete_results: false,
                items: vec![
                    Repository {
                        id: 1,
                        full_name: "acme/rising-rust".to_owned(),
                        html_url: "https://github.com/acme/rising-rust".to_owned(),
                        description: Some("A fast rising tool".to_owned()),
                        stars: 300,
                        forks: 40,
                        language: Some("Rust".to_owned()),
                        updated_at: now,
                        pushed_at: Some(now),
                        archived: false,
                        fork: false,
                        license: Some("MIT".to_owned()),
                        topics: vec!["cli".to_owned(), "tool".to_owned()],
                    },
                    Repository {
                        id: 2,
                        full_name: "acme/python-lib".to_owned(),
                        html_url: "https://github.com/acme/python-lib".to_owned(),
                        description: Some("Python helper".to_owned()),
                        stars: 100,
                        forks: 5,
                        language: Some("Python".to_owned()),
                        updated_at: now,
                        pushed_at: Some(now - Duration::days(2)),
                        archived: false,
                        fork: false,
                        license: None,
                        topics: vec!["cli".to_owned()],
                    },
                ],
            })
        }
    }

    #[tokio::test]
    async fn builds_category_weekly_query_and_computes_real_stats() {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let mock = WeeklyMock {
            queries: queries.clone(),
        };
        let mut req = WeeklyRequest {
            category: "rust".to_owned(),
            limit: 10,
            ..WeeklyRequest::default()
        };
        let now = Utc::now();
        // Rust 分类默认带 language:Rust 并在本地硬过滤，Python 仓库应被剔除。
        let report = fetch_weekly(&mock, &req, now).await.expect("weekly");
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].full_name, "acme/rising-rust");
        assert_eq!(report.stats.total_stars, 300);
        assert_eq!(report.stats.license_ratio, 1.0);
        assert!(report.markdown.contains("| 排名 | 仓库 |"));
        {
            let recorded = queries.lock().expect("queries");
            let (query, sort) = &recorded[0];
            assert!(query.contains("created:>="));
            assert!(query.contains("language:Rust"));
            assert_eq!(sort.as_deref(), Some("stars"));
        }

        // all 分类不做语言过滤，两个仓库都保留，License 比率为 1/2。
        let all_req = WeeklyRequest {
            category: "all".to_owned(),
            limit: 10,
            ..WeeklyRequest::default()
        };
        let all_report = fetch_weekly(&mock, &all_req, now)
            .await
            .expect("all weekly");
        assert_eq!(all_report.items.len(), 2);
        assert_eq!(all_report.stats.total_stars, 400);
        assert_eq!(all_report.stats.license_ratio, 0.5);

        // 非法分类直接拒绝，不发出请求。
        req.category = "unknown-cat".to_owned();
        assert!(fetch_weekly(&mock, &req, now).await.is_err());
        assert_eq!(queries.lock().expect("queries").len(), 2);
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StarSnapshotFile {
    schema_version: u32,
    baseline_taken_at_unix: i64,
    baseline_stars: BTreeMap<String, u64>,
    latest_stars: BTreeMap<String, u64>,
}

pub(crate) struct SnapshotOutcome {
    pub summary: Option<StarDeltaSummary>,
    pub deltas: std::collections::HashMap<String, i64>,
    pub note: String,
    pub write_error: Option<String>,
}

fn write_snapshot_file(path: &std::path::Path, file: &StarSnapshotFile) -> Option<String> {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Some(format!(
                "Star 快照目录创建失败（{}：{e}），本次仅保留内存结果，净增差值可能不完整。",
                parent.display()
            ));
        }
    }
    match serde_json::to_vec_pretty(file) {
        Ok(bytes) => std::fs::write(path, bytes).err().map(|e| {
            format!(
                "Star 快照文件写入失败（{}：{e}），下次对比可能缺少最新基准记录。",
                path.display()
            )
        }),
        Err(e) => Some(format!("Star 快照序列化失败：{e}")),
    }
}

/// 更新本地 Star 快照并计算真实期间差值：
/// - 首次运行建立基准快照；
/// - 基准满 5.0 天后开始给出真实差值；未满 5 天只报告积累进度，绝不估算；
/// - 窗口上限 21 天，超过后滚动重置基准，避免把数月累计差值当成周增 Star；
/// - 只对前后快照中都存在交集的仓库计算差值，窗口内新出现的仓库单独计数、不混入差值排序。
pub(crate) fn update_weekly_star_snapshot(
    dir: &std::path::Path,
    current_stars: &[(String, u64)],
    now: DateTime<Utc>,
) -> SnapshotOutcome {
    let path = dir.join("weekly-stars.json");
    let existing: Option<StarSnapshotFile> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .filter(|f: &StarSnapshotFile| f.schema_version == 1);

    let mut latest: BTreeMap<String, u64> = existing
        .as_ref()
        .map(|f| f.latest_stars.clone())
        .unwrap_or_default();
    for (name, stars) in current_stars {
        if !name.trim().is_empty() {
            latest.insert(name.clone(), *stars);
        }
    }
    if latest.len() > 2_000 {
        latest = latest.into_iter().take(2_000).collect();
    }
    let now_unix = now.timestamp();

    let (baseline_stars, baseline_ts, summary, deltas, note, _) = match &existing {
        None => (
            latest.clone(),
            now_unix,
            None,
            std::collections::HashMap::new(),
            "已建立本地 Star 基准快照（当前窗口第 0.0 天）。满 5.0 天后自动生成真实期间净增榜，在此之前不做任何估算。".to_owned(),
            true,
        ),
        Some(file) => {
            let age_secs = now_unix - file.baseline_taken_at_unix;
            let age_days = age_secs as f64 / 86_400.0;
            if age_secs < 0 {
                (
                    latest.clone(),
                    now_unix,
                    None,
                    std::collections::HashMap::new(),
                    "检测到系统时间早于上一份基准快照时间，已重置本地 Star 基准快照，5 天后恢复期间净增统计。".to_owned(),
                    true,
                )
            } else if age_days < 5.0 {
                (
                    file.baseline_stars.clone(),
                    file.baseline_taken_at_unix,
                    None,
                    std::collections::HashMap::new(),
                    format!("本地 Star 基准快照已积累 {age_days:.1} 天（满 5.0 天后自动生成真实期间净增榜，窗口最长 21 天；未满窗口前绝不估算）"),
                    false,
                )
            } else if age_days > 21.0 {
                (
                    latest.clone(),
                    now_unix,
                    None,
                    std::collections::HashMap::new(),
                    format!("上一份 Star 基准快照已积累 {age_days:.1} 天（超过 21 天窗口上限），为避免把跨月累计差值当作周榜，已重置基准快照；5 天后恢复生成真实期间净增榜"),
                    true,
                )
            } else {
                let mut deltas_map = std::collections::HashMap::new();
                let mut gainers = Vec::new();
                for (name, &start_stars) in &file.baseline_stars {
                    if let Some(&end_stars) = latest.get(name) {
                        let delta = end_stars as i64 - start_stars as i64;
                        deltas_map.insert(name.clone(), delta);
                        if delta > 0 {
                            gainers.push(StarDeltaItem {
                                full_name: name.clone(),
                                html_url: format!("https://github.com/{name}"),
                                start_stars,
                                end_stars,
                                delta_stars: delta,
                            });
                        }
                    }
                }
                let tracked_count = deltas_map.len();
                let positive_count = deltas_map.values().filter(|&&d| d > 0).count();
                let new_untracked_count = latest
                    .keys()
                    .filter(|k| !file.baseline_stars.contains_key(*k))
                    .count();
                gainers.sort_by(|a, b| {
                    b.delta_stars
                        .cmp(&a.delta_stars)
                        .then_with(|| b.end_stars.cmp(&a.end_stars))
                        .then_with(|| a.full_name.cmp(&b.full_name))
                });
                gainers.truncate(10);
                let baseline_at = DateTime::<Utc>::from_timestamp(file.baseline_taken_at_unix, 0)
                    .map(|d| d.to_rfc3339())
                    .unwrap_or_default();
                let window_days = (age_days * 10.0).round() / 10.0;
                let summary = StarDeltaSummary {
                    baseline_at,
                    window_days,
                    tracked_count,
                    positive_count,
                    new_untracked_count,
                    top_gainers: gainers,
                };
                let note = format!(
                    "本地 Star 基准对比窗口 {window_days:.1} 天：覆盖 {tracked_count} 个前后可比仓库，其中 {positive_count} 个净增为正；另有 {new_untracked_count} 个基准后新增跟踪仓库未计入差值"
                );
                (
                    file.baseline_stars.clone(),
                    file.baseline_taken_at_unix,
                    Some(summary),
                    deltas_map,
                    note,
                    false,
                )
            }
        }
    };
    let snapshot = StarSnapshotFile {
        schema_version: 1,
        baseline_taken_at_unix: baseline_ts,
        baseline_stars,
        latest_stars: latest,
    };
    let write_error = write_snapshot_file(&path, &snapshot);

    SnapshotOutcome {
        summary,
        deltas,
        note,
        write_error,
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn star_snapshot_only_reports_real_deltas_after_five_days_and_within_21_days() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let t0 = Utc.timestamp_opt(1_800_000_000, 0).unwrap();

        // 1. 首次建立快照：无差值。
        let first =
            update_weekly_star_snapshot(dir, &[("a/A".into(), 100), ("b/B".into(), 200)], t0);
        assert!(first.summary.is_none());
        assert!(first.deltas.is_empty());
        assert!(first.note.contains("已建立本地 Star 基准快照"));
        assert!(first.write_error.is_none());

        // 2. 2 天后 Star 大涨，但未满 5 天：绝不给估算差值。
        let two_days = update_weekly_star_snapshot(
            dir,
            &[("a/A".into(), 999), ("b/B".into(), 250)],
            t0 + Duration::days(2),
        );
        assert!(two_days.summary.is_none());
        assert!(two_days.deltas.is_empty());
        assert!(two_days.note.contains("2.0 天"));

        // 3. 6 天后：A 100->180 (+80)，B 200->250 (+50)，新仓库 C 500 星无基准不计入差值。
        let six_days = update_weekly_star_snapshot(
            dir,
            &[
                ("a/A".into(), 180),
                ("b/B".into(), 250),
                ("c/C".into(), 500),
            ],
            t0 + Duration::days(6),
        );
        let summary = six_days.summary.as_ref().expect("summary after 5 days");
        assert_eq!(summary.tracked_count, 2);
        assert_eq!(summary.positive_count, 2);
        assert_eq!(summary.new_untracked_count, 1);
        assert!((summary.window_days - 6.0).abs() < 0.05);
        assert_eq!(summary.top_gainers.len(), 2);
        assert_eq!(summary.top_gainers[0].full_name, "a/A");
        assert_eq!(summary.top_gainers[0].delta_stars, 80);
        assert_eq!(six_days.deltas.get("a/A"), Some(&80));
        assert_eq!(six_days.deltas.get("c/C"), None, "新仓库无基准不得有差值");

        // 4. 超 21 天窗口滚动重置基准，避免跨月差值冒充周榜。
        let thirty_days =
            update_weekly_star_snapshot(dir, &[("a/A".into(), 300)], t0 + Duration::days(30));
        assert!(thirty_days.summary.is_none());
        assert!(thirty_days.note.contains("超过 21 天窗口上限"));
    }
}
