//! gh-scout 的可复用搜索库。
//!
//! CLI 只是本库的一层薄封装；其他 Rust 程序可注入自己的 provider 和查询扩展器。

pub mod board;
pub mod config;
pub mod error;
pub mod expander;
pub mod github;
pub mod governor;
pub mod gui;
pub mod mcp;
pub mod model;
pub mod output;
pub mod rank;
pub mod search;
pub mod service;
pub mod weekly;

pub use board::{BoardFiles, BoardPair};
pub use config::{
    AiConfig, AppConfig, Dictionary, GuardConfig, RankingWeights, SearchConfig, TermRule,
};
pub use error::SearchError;
pub use expander::{AiExpander, OfflineExpander, QueryExpander};
pub use github::{GitHubClient, GitHubProvider};
pub use governor::{default_cache_root, GovernedProvider, GovernorStats};
pub use model::{
    ErrorResponse, ExpandedQuery, Expansion, QueryFailure, QueryIntent, Repository,
    RepositoryResult, ScoreBreakdown, SearchConcept, SearchPage, SearchRequest, SearchResponse,
    TargetKind, SCHEMA_VERSION,
};
pub use search::SearchEngine;
pub use service::{GhScoutService, ServiceSearchInput, ServiceStatus};
pub use weekly::{
    StarDeltaItem, StarDeltaSummary, WeeklyMode, WeeklyReport, WeeklyRequest, WeeklyStats,
};
