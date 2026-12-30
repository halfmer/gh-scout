use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::SearchError;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub ai: AiConfig,
    pub search: SearchConfig,
    pub ranking: RankingWeights,
    pub dictionary: Dictionary,
    pub dictionary_path: Option<PathBuf>,
    pub guard: GuardConfig,
    /// 默认是否把自然语言中推断出的编程语言作为硬过滤条件（显式 `--language` 始终硬过滤）。默认 true。
    pub strict_language_default: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            ai: AiConfig::default(),
            search: SearchConfig::default(),
            ranking: RankingWeights::default(),
            dictionary: Dictionary::default(),
            dictionary_path: None,
            guard: GuardConfig::default(),
            strict_language_default: true,
        }
    }
}

/// 防限流、缓存与 MCP/AI 调用的安全护栏配置。所有数值均可手动调节。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardConfig {
    /// 相邻两次真实 GitHub HTTP 请求的最小间隔（毫秒）。
    pub min_interval_ms: u64,
    /// 相同查询结果在本地内存中的缓存有效期（秒），0 表示关闭缓存。
    pub cache_ttl_seconds: u64,
    /// 单次搜索允许发起的真实 GitHub API 请求预算上限。
    pub max_requests_per_search: usize,
    /// 触发 GitHub 限流后的熔断冷却秒数（冷却期内优先读缓存，不再请求接口）。
    pub rate_limit_cooldown_seconds: u64,
    /// AI 扩展失败后的熔断冷却秒数，防止每次搜索都反复调用失败的模型接口。
    pub ai_cooldown_seconds: u64,
    /// MCP 单次 tools/call 允许的最大 limit。
    pub mcp_max_limit: usize,
    /// MCP 单次 tools/call 允许的最大查询组数。
    pub mcp_max_queries: usize,
    /// MCP 相邻两次搜索工具调用的最小间隔（毫秒）。
    pub mcp_min_interval_ms: u64,
    /// 是否启用跨进程磁盘缓存（CLI 子进程 / GUI / MCP 之间共享搜索结果，减少重复消耗配额）。
    pub disk_cache_enabled: bool,
    /// 自定义缓存与快照根目录；None 使用系统缓存目录（Windows 为 %LOCALAPPDATA%\gh-scout）。
    /// 若希望缓存放 D 盘，可设置为如 "D:\\gh-scout-cache"。
    pub disk_cache_dir: Option<String>,
    /// 磁盘搜索缓存最大保留条数（超出后清理过期文件并淘汰最旧条目，严格控制磁盘占用）。
    pub disk_cache_max_entries: usize,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            min_interval_ms: 1200,
            cache_ttl_seconds: 600,
            max_requests_per_search: 12,
            rate_limit_cooldown_seconds: 120,
            ai_cooldown_seconds: 300,
            mcp_max_limit: 20,
            mcp_max_queries: 4,
            mcp_min_interval_ms: 4000,
            disk_cache_enabled: true,
            disk_cache_dir: None,
            disk_cache_max_entries: 200,
        }
    }
}

impl GuardConfig {
    pub fn validate(&self) -> Result<(), SearchError> {
        if self.min_interval_ms > 60_000 {
            return Err(SearchError::Config(
                "guard.min_interval_ms 不能大于 60000".to_owned(),
            ));
        }
        if self.cache_ttl_seconds > 86_400 {
            return Err(SearchError::Config(
                "guard.cache_ttl_seconds 不能大于 86400".to_owned(),
            ));
        }
        if !(1..=200).contains(&self.max_requests_per_search) {
            return Err(SearchError::Config(
                "guard.max_requests_per_search 必须在 1 到 200 之间".to_owned(),
            ));
        }
        if !(1..=3600).contains(&self.rate_limit_cooldown_seconds) {
            return Err(SearchError::Config(
                "guard.rate_limit_cooldown_seconds 必须在 1 到 3600 之间".to_owned(),
            ));
        }
        if !(1..=86_400).contains(&self.ai_cooldown_seconds) {
            return Err(SearchError::Config(
                "guard.ai_cooldown_seconds 必须在 1 到 86400 之间".to_owned(),
            ));
        }
        if !(1..=100).contains(&self.mcp_max_limit) {
            return Err(SearchError::Config(
                "guard.mcp_max_limit 必须在 1 到 100 之间".to_owned(),
            ));
        }
        if !(3..=8).contains(&self.mcp_max_queries) {
            return Err(SearchError::Config(
                "guard.mcp_max_queries 必须在 3 到 8 之间".to_owned(),
            ));
        }
        if self.mcp_min_interval_ms > 120_000 {
            return Err(SearchError::Config(
                "guard.mcp_min_interval_ms 不能大于 120000".to_owned(),
            ));
        }
        if !(5..=5_000).contains(&self.disk_cache_max_entries) {
            return Err(SearchError::Config(
                "guard.disk_cache_max_entries 必须在 5 到 5000 之间".to_owned(),
            ));
        }
        if let Some(dir) = &self.disk_cache_dir {
            if dir.contains('\0')
                || dir.contains('\n')
                || dir.contains('\r')
                || dir.chars().count() > 260
            {
                return Err(SearchError::Config(
                    "guard.disk_cache_dir 路径不合法（长度超过 260 或含换行/空字符）".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

impl AppConfig {
    pub fn load(path: Option<&Path>) -> Result<Self, SearchError> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let mut config: Self = load_from_path(path)?;
        if let Some(dictionary_path) = config.dictionary_path.clone() {
            let resolved = if dictionary_path.is_absolute() {
                dictionary_path
            } else {
                path.parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(dictionary_path)
            };
            let file_dictionary: Dictionary = load_from_path(&resolved)?;
            let mut terms = config.dictionary.terms;
            terms.extend(file_dictionary.terms);
            config.dictionary.terms = terms;
        }
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), SearchError> {
        if !(3..=8).contains(&self.search.max_queries) {
            return Err(SearchError::Config(
                "search.max_queries 必须在 3 到 8 之间".to_owned(),
            ));
        }
        if self.search.timeout_seconds == 0 || self.ai.timeout_seconds == 0 {
            return Err(SearchError::Config("超时时间必须大于 0 秒".to_owned()));
        }
        if self.ai.enabled && self.ai.model.trim().is_empty() {
            return Err(SearchError::Config(
                "启用 AI 时 ai.model 不能为空".to_owned(),
            ));
        }
        self.guard.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    pub max_queries: usize,
    pub timeout_seconds: u64,
    pub max_retries: usize,
    pub per_query_limit: Option<usize>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            max_queries: 6,
            timeout_seconds: 20,
            max_retries: 2,
            per_query_limit: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub enabled: bool,
    /// OpenAI 兼容服务的 /v1 地址，也可直接填到 /chat/completions。
    pub base_url: String,
    pub model: String,
    /// 只保存环境变量名，不把 API Key 写入配置文件。
    pub api_key_env: String,
    pub timeout_seconds: u64,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "https://api.openai.com/v1".to_owned(),
            model: "gpt-4o-mini".to_owned(),
            api_key_env: "OPENAI_API_KEY".to_owned(),
            timeout_seconds: 30,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Dictionary {
    pub terms: Vec<TermRule>,
}

/// 一条离线术语规则。所有字段均可省略，触发词支持中文、英文或混合文本。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TermRule {
    pub triggers: Vec<String>,
    pub english: Vec<String>,
    pub aliases: Vec<String>,
    pub topics: Vec<String>,
    pub languages: Vec<String>,
    pub platforms: Vec<String>,
    pub domain: Option<String>,
    pub feature: Option<String>,
}

/// 所有排序权重集中在配置中，支持在 YAML/TOML/JSON 中覆盖。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RankingWeights {
    pub bm25: f64,
    pub rank_fusion: f64,
    pub name_match: f64,
    pub description_match: f64,
    pub topic_match: f64,
    pub readme_match: f64,
    pub query_coverage: f64,
    pub stars: f64,
    pub forks: f64,
    pub pushed_recent: f64,
    pub updated_recent: f64,
    pub license: f64,
    pub topics_present: f64,
    pub readme_evidence: f64,
    pub language_match: f64,
    pub archived_penalty: f64,
    pub fork_penalty: f64,
    pub target_type_match: f64,
    pub target_type_mismatch_penalty: f64,
    pub domain_conflict_penalty: f64,
    pub specific_phrase_bonus: f64,
    pub precision_combo_match: f64,
    /// 本地 TF-IDF 词袋余弦相似度权重（纯离线计算，不调用外部向量服务）。
    pub semantic_similarity: f64,
    /// 开启 deep_readme 精排后，README 正文中每命中一个核心术语的加分（最多计 4 个）。
    pub readme_deep_match: f64,
}

impl Default for RankingWeights {
    fn default() -> Self {
        Self {
            bm25: 26.0,
            rank_fusion: 8.0,
            name_match: 12.0,
            description_match: 6.0,
            topic_match: 8.0,
            readme_match: 4.0,
            query_coverage: 10.0,
            stars: 4.0,
            forks: 2.0,
            pushed_recent: 6.0,
            updated_recent: 3.0,
            license: 2.0,
            topics_present: 2.0,
            readme_evidence: 2.0,
            language_match: 8.0,
            archived_penalty: 12.0,
            fork_penalty: 4.0,
            target_type_match: 10.0,
            target_type_mismatch_penalty: 12.0,
            domain_conflict_penalty: 24.0,
            specific_phrase_bonus: 5.0,
            precision_combo_match: 10.0,
            semantic_similarity: 12.0,
            readme_deep_match: 3.0,
        }
    }
}

fn load_from_path<T: DeserializeOwned>(path: &Path) -> Result<T, SearchError> {
    let content = fs::read_to_string(path)
        .map_err(|error| SearchError::Config(format!("无法读取 {}：{error}", path.display())))?;
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    let parsed: Result<T, String> = match extension.as_deref() {
        Some("json") => serde_json::from_str(&content).map_err(|error| error.to_string()),
        Some("toml") => toml::from_str(&content).map_err(|error| error.to_string()),
        Some("yaml" | "yml") => serde_yaml::from_str(&content).map_err(|error| error.to_string()),
        _ => {
            return Err(SearchError::Config(format!(
                "{} 的扩展名不受支持，请使用 .json、.toml、.yaml 或 .yml",
                path.display()
            )))
        }
    };
    parsed.map_err(|error| SearchError::Config(format!("无法解析 {}：{error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_dictionary_in_json_toml_and_yaml() {
        let directory = tempfile::tempdir().expect("tempdir");
        let cases = [
            (
                "dictionary.json",
                r#"{"terms":[{"triggers":["逻辑分析仪"],"english":["logic analyzer"]}]}"#,
            ),
            (
                "dictionary.toml",
                "[[terms]]\ntriggers = [\"逻辑分析仪\"]\nenglish = [\"logic analyzer\"]\n",
            ),
            (
                "dictionary.yaml",
                "terms:\n  - triggers: [逻辑分析仪]\n    english: [logic analyzer]\n",
            ),
        ];
        for (name, content) in cases {
            let path = directory.path().join(name);
            fs::write(&path, content).expect("write dictionary");
            let dictionary: Dictionary = load_from_path(&path).expect("parse dictionary");
            assert_eq!(dictionary.terms[0].english[0], "logic analyzer");
        }
    }
}
