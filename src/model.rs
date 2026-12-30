use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::SearchError;

pub const SCHEMA_VERSION: &str = "1.0";

/// 一次搜索的全部用户约束。日期使用 YYYY-MM-DD，limit 范围为 1..=100。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchRequest {
    pub query: String,
    pub limit: usize,
    pub language: Option<String>,
    pub min_stars: Option<u64>,
    pub pushed_after: Option<String>,
    pub topic: Option<String>,
    pub include_forks: bool,
    pub include_archived: bool,
    /// 每轮生成的最大不同查询数，建议 3..=8。
    pub max_queries: usize,
    /// 可选的每查询召回上限；None 由搜索引擎按 limit 决定。
    pub per_query_limit: Option<usize>,
    /// 开启后，对初排前 N 个候选读取真实 README 正文做核心术语证据加分（默认关闭）。
    #[serde(default)]
    pub deep_readme: bool,
    /// README 精排考察的初排候选数量（1～8，默认 3）。
    #[serde(default)]
    pub readme_top_n: Option<usize>,
    /// 仅保留文件树中同时找到原理图和 PCB 设计文件的仓库。
    #[serde(default)]
    pub board_pairs: bool,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }
}

impl Default for SearchRequest {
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
            max_queries: 6,
            per_query_limit: None,
            deep_readme: false,
            readme_top_n: None,
            board_pairs: false,
        }
    }
}

/// 目标产物形态：用于精准匹配工具、库或驱动，避免把驱动库误判为调试工具。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Tool,
    Library,
    Driver,
    Board,
    #[default]
    General,
}

/// 同一个检索概念的写法。匹配多种写法只记一个概念。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchConcept {
    pub term: String,
    pub variants: Vec<String>,
    pub topic: Option<String>,
    pub modifier: bool,
}

/// 从自然语言中提取出的意图；原始查询始终独立保留。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryIntent {
    pub original_query: String,
    pub domains: Vec<String>,
    pub features: Vec<String>,
    pub languages: Vec<String>,
    pub platforms: Vec<String>,
    pub constraints: Vec<String>,
    pub english_terms: Vec<String>,
    #[serde(default)]
    pub concepts: Vec<SearchConcept>,
    #[serde(default)]
    pub target_kind: TargetKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExpandedQuery {
    pub id: String,
    pub query: String,
    pub strategy: String,
    pub terms: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Expansion {
    pub intent: QueryIntent,
    pub queries: Vec<ExpandedQuery>,
    pub warnings: Vec<String>,
}

/// Provider 返回的单页仓库搜索结果，与具体 HTTP DTO 解耦。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchPage {
    pub total_count: u64,
    pub incomplete_results: bool,
    pub items: Vec<Repository>,
}

/// GitHub 实际返回或可由其直接推导的仓库字段。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Repository {
    pub id: u64,
    pub full_name: String,
    pub html_url: String,
    pub description: Option<String>,
    pub stars: u64,
    pub forks: u64,
    pub language: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub pushed_at: Option<DateTime<Utc>>,
    pub archived: bool,
    pub fork: bool,
    pub license: Option<String>,
    pub topics: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    #[serde(default)]
    pub bm25: f64,
    #[serde(default)]
    pub rank_fusion: f64,
    pub text_relevance: f64,
    pub query_coverage: f64,
    pub community: f64,
    pub maintenance: f64,
    pub metadata: f64,
    pub language: f64,
    #[serde(default)]
    pub target_type: f64,
    /// 本地 TF-IDF 余弦相似度得分（未开启或不可计算时为 0）。
    #[serde(default)]
    pub semantic: f64,
    pub penalties: f64,
    pub total: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryResult {
    #[serde(flatten)]
    pub repository: Repository,
    pub score: f64,
    pub score_breakdown: ScoreBreakdown,
    pub matched_queries: Vec<String>,
    /// 仅表示至少一个 in:readme 查询命中，不伪造 GitHub 未返回的 README 状态。
    pub readme_evidence: bool,
    /// 仅核对默认分支文件路径，不承诺电气一致性或可制造性。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_pairs: Vec<crate::BoardPair>,
    pub match_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryFailure {
    pub query: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub schema_version: String,
    pub original_query: String,
    pub intent: QueryIntent,
    pub generated_queries: Vec<ExpandedQuery>,
    pub repositories: Vec<RepositoryResult>,
    pub returned_count: usize,
    pub total_candidates: usize,
    pub partial: bool,
    pub warnings: Vec<String>,
    pub failures: Vec<QueryFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub schema_version: String,
    pub error: ErrorBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    pub rate_limit_reset: Option<String>,
}

impl ErrorResponse {
    pub fn from_error(error: &SearchError) -> Self {
        Self {
            schema_version: SCHEMA_VERSION.to_owned(),
            error: ErrorBody {
                code: error.code().to_owned(),
                message: error.to_string(),
                rate_limit_reset: error.rate_limit_reset().map(str::to_owned),
            },
        }
    }
}
