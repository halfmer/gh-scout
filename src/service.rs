use std::{
    collections::HashMap,
    env,
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::{
    weekly::{fetch_weekly, to_markdown},
    AiExpander, AppConfig, GitHubClient, GitHubProvider, GovernedProvider, GuardConfig,
    OfflineExpander, QueryExpander, RankingWeights, SearchEngine, SearchError, SearchRequest,
    SearchResponse, WeeklyReport, WeeklyRequest, SCHEMA_VERSION,
};

fn default_limit() -> usize {
    10
}

/// 统一给 GUI、MCP 与 CLI 使用的搜索入参。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ServiceSearchInput {
    pub query: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    pub language: Option<String>,
    pub min_stars: Option<u64>,
    pub pushed_after: Option<String>,
    pub topic: Option<String>,
    pub include_forks: bool,
    pub include_archived: bool,
    pub max_queries: Option<usize>,
    pub per_query_limit: Option<usize>,
    pub strict_language: Option<bool>,
    pub request_budget: Option<usize>,
    /// 对初排前 N 个候选拉取真实 README 正文做关键词证据精排（默认 false）。
    pub deep_readme: bool,
    /// README 精排候选数（1～8，默认 3）。
    pub readme_top_n: Option<usize>,
    pub board_pairs: bool,
}

impl Default for ServiceSearchInput {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: 10,
            language: None,
            min_stars: None,
            pushed_after: None,
            topic: None,
            include_forks: false,
            include_archived: false,
            max_queries: None,
            per_query_limit: None,
            strict_language: None,
            request_budget: None,
            deep_readme: false,
            readme_top_n: None,
            board_pairs: false,
        }
    }
}

impl From<ServiceSearchInput> for SearchRequest {
    fn from(input: ServiceSearchInput) -> Self {
        Self {
            query: input.query,
            limit: input.limit,
            language: input.language,
            min_stars: input.min_stars,
            pushed_after: input.pushed_after,
            topic: input.topic,
            include_forks: input.include_forks,
            include_archived: input.include_archived,
            max_queries: input.max_queries.unwrap_or(6),
            per_query_limit: input.per_query_limit,
            deep_readme: input.deep_readme,
            readme_top_n: input.readme_top_n,
            board_pairs: input.board_pairs,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub schema_version: String,
    pub version: String,
    pub token_configured: bool,
    pub ai_enabled: bool,
    pub strict_language_default: bool,
    pub guard: GuardConfig,
    pub stats: crate::governor::GovernorStats,
    pub exe_path: String,
    pub mcp_config: serde_json::Value,
}

struct WeeklyCacheEntry {
    stored_at: Instant,
    report: WeeklyReport,
}

#[derive(Default)]
struct McpPacer {
    next_allowed_at: Option<Instant>,
    calls: u64,
}

/// GUI、MCP 与 CLI 共用的核心服务层，集中管理缓存、节流与手动可调参数。
pub struct GhScoutService {
    config: AppConfig,
    provider: Arc<GovernedProvider>,
    expander: Arc<dyn QueryExpander>,
    weights: RankingWeights,
    ai_enabled: bool,
    strict_language_default: RwLock<bool>,
    weekly_cache: Mutex<HashMap<String, WeeklyCacheEntry>>,
    mcp_pacer: Mutex<McpPacer>,
    /// 是否允许写入磁盘（`from_config` 为 true；`with_provider` mock 注入默认 false 保护测试环境）。
    persistent_storage: bool,
    snapshot_dir: RwLock<Option<std::path::PathBuf>>,
    startup_warnings: Vec<String>,
}

fn default_snapshot_dir(custom_root: &Option<String>) -> std::path::PathBuf {
    let root = custom_root
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(crate::governor::default_cache_root);
    root.join("weekly-snapshots")
}

impl GhScoutService {
    /// 标准装配入口：根据配置构建 GitHub 客户端、离线/AI 扩展器与防限流装饰器（含跨进程磁盘缓存）。
    pub fn from_config(config: AppConfig, no_ai: bool) -> Result<Arc<Self>, SearchError> {
        config.guard.validate()?;
        let client = GitHubClient::from_env(&config.search)?;
        let offline = OfflineExpander::new(config.dictionary.clone());
        let ai_enabled = config.ai.enabled && !no_ai;
        let expander: Arc<dyn QueryExpander> = if ai_enabled {
            Arc::new(AiExpander::with_cooldown(
                offline,
                config.ai.clone(),
                config.guard.ai_cooldown_seconds,
            )?)
        } else {
            Arc::new(offline)
        };
        let governed = Arc::new(GovernedProvider::with_persistent_cache(
            Arc::new(client),
            config.guard.clone(),
            None,
        ));
        let mut startup_warnings = Vec::new();
        if let Some(w) = governed.take_setup_warning() {
            startup_warnings.push(w);
        }
        let snapshot_dir = if config.guard.disk_cache_enabled {
            let snap = default_snapshot_dir(&config.guard.disk_cache_dir);
            match std::fs::create_dir_all(&snap) {
                Ok(()) => Some(snap),
                Err(e) => {
                    startup_warnings.push(format!(
                        "周榜本地 Star 快照目录创建失败（{}：{e}），本次仅展示 API 直接榜单，不做期间净增估算。",
                        snap.display()
                    ));
                    None
                }
            }
        } else {
            None
        };
        let strict_default = config.strict_language_default;
        Ok(Arc::new(Self {
            weights: config.ranking.clone(),
            strict_language_default: RwLock::new(strict_default),
            config,
            provider: governed,
            expander,
            ai_enabled,
            weekly_cache: Mutex::new(HashMap::new()),
            mcp_pacer: Mutex::new(McpPacer::default()),
            persistent_storage: true,
            snapshot_dir: RwLock::new(snapshot_dir),
            startup_warnings,
        }))
    }

    /// 可注入任意 provider（如 mock 或自定义 base_url 客户端）的构造函数，供测试与二次集成使用。
    /// 默认不启用磁盘搜索缓存与 Star 快照，确保 mock 测试不会写入或读取用户真实缓存文件。
    pub fn with_provider(
        config: AppConfig,
        inner_provider: Arc<dyn GitHubProvider>,
        expander: Arc<dyn QueryExpander>,
    ) -> Arc<Self> {
        let ai_enabled = config.ai.enabled;
        let governed = Arc::new(GovernedProvider::new(inner_provider, config.guard.clone()));
        Arc::new(Self {
            weights: config.ranking.clone(),
            strict_language_default: RwLock::new(true),
            config,
            provider: governed,
            expander,
            ai_enabled,
            weekly_cache: Mutex::new(HashMap::new()),
            mcp_pacer: Mutex::new(McpPacer::default()),
            persistent_storage: false,
            snapshot_dir: RwLock::new(None),
            startup_warnings: Vec::new(),
        })
    }

    /// 显式设置本地 Star 快照目录（用于测试隔离目录或二次开发者自定义存储位置）；None 关闭快照。
    pub fn set_snapshot_storage(&self, dir: Option<std::path::PathBuf>) -> Result<(), SearchError> {
        if let Some(path) = &dir {
            std::fs::create_dir_all(path).map_err(|e| {
                SearchError::Config(format!("无法创建 Star 快照目录 {}：{e}", path.display()))
            })?;
        }
        *self
            .snapshot_dir
            .write()
            .map_err(|_| SearchError::Provider("快照目录锁异常".to_owned()))? = dir;
        Ok(())
    }

    pub fn guard_settings(&self) -> GuardConfig {
        self.provider.settings()
    }

    pub fn strict_language(&self) -> bool {
        self.strict_language_default
            .read()
            .map(|value| *value)
            .unwrap_or(true)
    }

    pub fn update_guard(
        &self,
        guard: GuardConfig,
        strict_language_default: Option<bool>,
    ) -> Result<(), SearchError> {
        guard.validate()?;
        self.provider.update_settings(guard.clone())?;
        if self.persistent_storage {
            let next_snapshot = if guard.disk_cache_enabled {
                let snap = default_snapshot_dir(&guard.disk_cache_dir);
                if std::fs::create_dir_all(&snap).is_ok() {
                    Some(snap)
                } else {
                    self.snapshot_dir.read().ok().and_then(|g| g.clone())
                }
            } else {
                None
            };
            if let Ok(mut slot) = self.snapshot_dir.write() {
                *slot = next_snapshot;
            }
        }
        if let Some(strict) = strict_language_default {
            let mut stored = self
                .strict_language_default
                .write()
                .map_err(|_| SearchError::Provider("语言过滤配置锁异常".to_owned()))?;
            *stored = strict;
        }
        Ok(())
    }

    pub fn clear_cache(&self) {
        self.provider.clear_cache();
        if let Ok(mut cache) = self.weekly_cache.lock() {
            cache.clear();
        }
    }

    pub fn reset_circuit(&self) {
        self.provider.reset_circuit();
    }

    pub fn status(&self) -> ServiceStatus {
        let exe_path = env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "gh-scout.exe".to_owned());
        ServiceStatus {
            schema_version: SCHEMA_VERSION.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            token_configured: env::var("GITHUB_TOKEN")
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false),
            ai_enabled: self.ai_enabled,
            strict_language_default: self.strict_language(),
            guard: self.guard_settings(),
            stats: self.provider.stats(),
            mcp_config: crate::mcp::build_mcp_config_snippet(&exe_path),
            exe_path,
        }
    }

    pub async fn search(&self, input: ServiceSearchInput) -> Result<SearchResponse, SearchError> {
        let strict = input
            .strict_language
            .unwrap_or_else(|| self.strict_language());
        let default_budget = self.guard_settings().max_requests_per_search;
        let budget = input.request_budget.or(if default_budget > 0 {
            Some(default_budget)
        } else {
            None
        });
        let mut request: SearchRequest = input.into();
        if request.max_queries == 0 {
            request.max_queries = self.config.search.max_queries;
        }
        let engine = SearchEngine::new(
            self.provider.clone(),
            self.expander.clone(),
            self.weights.clone(),
        )
        .with_request_budget(budget)
        .with_strict_language(strict);
        let mut response = engine.search(request).await?;
        for warning in &self.startup_warnings {
            if !response.warnings.contains(warning) {
                response.warnings.push(warning.clone());
            }
        }
        Ok(response)
    }

    pub async fn weekly(&self, request: WeeklyRequest) -> Result<WeeklyReport, SearchError> {
        let settings = self.guard_settings();
        let cache_key = format!(
            "{:?}\u{1f}{}\u{1f}{}\u{1f}{:?}\u{1f}{}",
            request.mode,
            request.category,
            request.language.clone().unwrap_or_default(),
            request.min_stars,
            request.limit
        );
        if !request.force_refresh && settings.cache_ttl_seconds > 0 {
            if let Some(report) = self.get_weekly_cache(&cache_key, settings.cache_ttl_seconds) {
                return Ok(report);
            }
        }

        let ttl = settings.cache_ttl_seconds;
        let fetch_result = fetch_weekly(self.provider.as_ref(), &request, chrono::Utc::now()).await;
        match fetch_result {
            Ok(mut report) => {
                report.cached = false;
                self.attach_weekly_snapshot(&mut report);
                for warning in &self.startup_warnings {
                    if !report.warnings.contains(warning) {
                        report.warnings.push(warning.clone());
                    }
                }
                report.markdown = to_markdown(&report);
                if ttl > 0 {
                    if let Ok(mut cache) = self.weekly_cache.lock() {
                        if cache.len() > 64 {
                            cache.clear();
                        }
                        cache.insert(
                            cache_key,
                            WeeklyCacheEntry {
                                stored_at: Instant::now(),
                                report: report.clone(),
                            },
                        );
                    }
                }
                Ok(report)
            }
            Err(error @ SearchError::RateLimited { .. }) => {
                // 限流时优先回退最近一次可用的缓存榜单（即使已过 TTL），避免向用户展示空白。
                let stale = self
                    .weekly_cache
                    .lock()
                    .ok()
                    .and_then(|cache| cache.get(&cache_key).map(|entry| entry.report.clone()));
                if let Some(mut cached) = stale {
                    cached.cached = true;
                    cached.warnings.push(format!(
                        "GitHub 当前限流，已回退展示最近一次缓存的周榜（生成于 {}），未额外消耗搜索配额",
                        cached.generated_at
                    ));
                    cached.markdown = to_markdown(&cached);
                    return Ok(cached);
                }
                Err(error)
            }
            Err(other) => Err(other),
        }
    }

    fn attach_weekly_snapshot(&self, report: &mut WeeklyReport) {
        let dir = self.snapshot_dir.read().ok().and_then(|g| g.clone());
        if let Some(dir) = dir {
            let pairs: Vec<(String, u64)> = report
                .items
                .iter()
                .map(|item| (item.full_name.clone(), item.stars))
                .collect();
            let outcome =
                crate::weekly::update_weekly_star_snapshot(&dir, &pairs, chrono::Utc::now());
            report.star_snapshot_note = Some(outcome.note.clone());
            report.star_delta = outcome.summary.clone();
            if let Some(write_err) = outcome.write_error {
                report.warnings.push(write_err);
            }
            for item in report.items.iter_mut() {
                if let Some(delta) = outcome.deltas.get(&item.full_name) {
                    item.period_star_delta = Some(*delta);
                    if report.mode == crate::WeeklyMode::PeriodStars {
                        item.highlights
                            .push(format!("本地快照窗口期间净增 {delta:+} ★"));
                    }
                }
            }
            if report.mode == crate::WeeklyMode::PeriodStars {
                report
                    .items
                    .sort_by(|a, b| match (a.period_star_delta, b.period_star_delta) {
                        (Some(da), Some(db)) => db
                            .cmp(&da)
                            .then_with(|| b.stars.cmp(&a.stars))
                            .then_with(|| a.full_name.cmp(&b.full_name)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => b
                            .stars
                            .cmp(&a.stars)
                            .then_with(|| a.full_name.cmp(&b.full_name)),
                    });
                for (index, item) in report.items.iter_mut().enumerate() {
                    item.rank = index + 1;
                }
                report.data_scope =
                    format!("{} 本地快照差值口径：{}", report.data_scope, outcome.note);
                if outcome.summary.is_none() {
                    report.warnings.push(outcome.note.clone());
                }
                report.stats = crate::weekly::compute_stats(&report.items, chrono::Utc::now());
            }
        } else {
            let note = if self.guard_settings().disk_cache_enabled {
                "当前为自定义 Provider 注入模式，未启用本地 Star 快照存储，不做期间净增估算。"
                    .to_owned()
            } else {
                "已在设置中关闭磁盘存储（disk_cache_enabled=false），本地 Star 快照暂停记录，不做期间净增估算。".to_owned()
            };
            report.star_snapshot_note = Some(note.clone());
            if report.mode == crate::WeeklyMode::PeriodStars {
                report.warnings.push(note);
            }
        }
    }

    /// MCP tools/call 专用入口：强制执行 MCP 限流护栏（最小间隔、limit/查询数上限与缓存优先）。
    pub async fn mcp_search(
        &self,
        mut input: ServiceSearchInput,
    ) -> Result<SearchResponse, SearchError> {
        let settings = self.guard_settings();
        let now = Instant::now();
        let wait = {
            let mut pacer = self
                .mcp_pacer
                .lock()
                .map_err(|_| SearchError::Provider("MCP 节流锁异常".to_owned()))?;
            pacer.calls += 1;
            let start_at = match pacer.next_allowed_at {
                Some(at) if at > now => at,
                _ => now,
            };
            let wait = start_at.saturating_duration_since(now);
            pacer.next_allowed_at =
                Some(start_at + std::time::Duration::from_millis(settings.mcp_min_interval_ms));
            wait
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }

        input.limit = input.limit.clamp(1, settings.mcp_max_limit);
        input.readme_top_n = input.readme_top_n.map(|n| n.clamp(1, 3));
        let desired_queries = input
            .max_queries
            .unwrap_or(settings.mcp_max_queries)
            .clamp(3, settings.mcp_max_queries);
        input.max_queries = Some(desired_queries);
        let mcp_budget = desired_queries
            .saturating_mul(2)
            .min(settings.max_requests_per_search);
        input.request_budget = Some(
            input
                .request_budget
                .map_or(mcp_budget, |b| b.min(mcp_budget)),
        );
        self.search(input).await
    }

    pub async fn mcp_weekly(
        &self,
        mut request: WeeklyRequest,
    ) -> Result<WeeklyReport, SearchError> {
        let settings = self.guard_settings();
        request.limit = request.limit.clamp(1, settings.mcp_max_limit);
        // MCP 模式下禁止 AI 绕过缓存强刷，除非显式在 UI 手动操作。
        request.force_refresh = false;
        self.weekly(request).await
    }

    fn get_weekly_cache(&self, key: &str, ttl_seconds: u64) -> Option<WeeklyReport> {
        let mut cache = self.weekly_cache.lock().ok()?;
        let entry = cache.get(key)?;
        if entry.stored_at.elapsed().as_secs() < ttl_seconds {
            let mut report = entry.report.clone();
            report.cached = true;
            return Some(report);
        }
        // 仅淘汰过期的键，避免误删其它分类未过期的缓存。
        cache.remove(key);
        None
    }
}
