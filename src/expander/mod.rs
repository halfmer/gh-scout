mod ai;
mod lexicon;
mod offline;
mod planner;

use async_trait::async_trait;
use serde::Deserialize;

pub use ai::AiExpander;
pub use offline::OfflineExpander;

use crate::{ExpandedQuery, Expansion, QueryIntent, SearchError, SearchRequest};

/// 可插拔的查询扩展接口。实现必须保留 original_query，并应用显式用户约束。
#[async_trait]
pub trait QueryExpander: Send + Sync {
    async fn expand(&self, request: &SearchRequest) -> Result<Expansion, SearchError>;

    /// 利用首页结果改写最后一个检索式。自定义扩展器默认保留原有计划。
    fn follow_up(
        &self,
        _request: &SearchRequest,
        _expansion: &Expansion,
        _top: &[&crate::Repository],
    ) -> Option<ExpandedQuery> {
        None
    }
}

#[derive(Debug, Clone)]
pub(crate) struct QueryDraft {
    pub query: String,
    pub strategy: String,
    pub terms: Vec<String>,
}

impl QueryDraft {
    pub fn new(query: impl Into<String>, strategy: impl Into<String>, terms: Vec<String>) -> Self {
        Self {
            query: query.into(),
            strategy: strategy.into(),
            terms,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct AiPayload {
    #[serde(default)]
    pub translations: Vec<String>,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub queries: Vec<String>,
}

pub(crate) fn effective_language(request: &SearchRequest, intent: &QueryIntent) -> Option<String> {
    request.language.clone().or_else(|| {
        if intent.languages.len() == 1 {
            intent.languages.first().cloned()
        } else {
            None
        }
    })
}

/// 统一附加过滤条件，并移除 AI 可能生成的不兼容条件。
pub(crate) fn finalize_queries(
    request: &SearchRequest,
    intent: &QueryIntent,
    drafts: Vec<QueryDraft>,
) -> Vec<ExpandedQuery> {
    let qualifiers = mandatory_qualifiers(request, intent);
    let mut finalized = Vec::new();
    for draft in drafts {
        let base = strip_controlled_qualifiers(&draft.query, request.topic.is_some());
        if base.is_empty() {
            continue;
        }
        let query = qualifiers
            .iter()
            .fold(base, |query, qualifier| format!("{query} {qualifier}"))
            .trim()
            .to_owned();
        // GitHub 仓库搜索查询长度有限；过长的自定义/AI 查询不应发给 API。
        if query.is_empty() || query.chars().count() > 256 {
            continue;
        }
        if finalized
            .iter()
            .any(|existing: &ExpandedQuery| existing.query.eq_ignore_ascii_case(&query))
        {
            continue;
        }
        finalized.push(ExpandedQuery {
            id: format!("q{}", finalized.len() + 1),
            query,
            strategy: draft.strategy,
            terms: draft.terms,
        });
        if finalized.len() >= request.max_queries {
            break;
        }
    }
    finalized
}

fn mandatory_qualifiers(request: &SearchRequest, intent: &QueryIntent) -> Vec<String> {
    let mut qualifiers = Vec::new();
    if let Some(language) = effective_language(request, intent) {
        qualifiers.push(format!("language:{language}"));
    }
    if let Some(min_stars) = request.min_stars {
        qualifiers.push(format!("stars:>={min_stars}"));
    }
    if let Some(date) = &request.pushed_after {
        qualifiers.push(format!("pushed:>={date}"));
    }
    if let Some(topic) = &request.topic {
        qualifiers.push(format!("topic:{topic}"));
    }
    if !request.include_archived {
        qualifiers.push("archived:false".to_owned());
    }
    qualifiers.push(format!("fork:{}", request.include_forks));
    qualifiers
}

fn strip_controlled_qualifiers(query: &str, has_required_topic: bool) -> String {
    query
        .split_whitespace()
        .filter(|token| {
            let lower = token.to_ascii_lowercase();
            !["language:", "stars:", "pushed:", "archived:", "fork:"]
                .iter()
                .any(|prefix| lower.starts_with(prefix))
                && !(has_required_topic && lower.starts_with("topic:"))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn push_unique(values: &mut Vec<String>, value: impl Into<String>) {
    let value = value.into();
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return;
    }
    if !values
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        values.push(trimmed.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_filters_override_generated_conflicts() {
        let mut request = SearchRequest::new("test");
        request.language = Some("Rust".to_owned());
        request.min_stars = Some(100);
        request.pushed_after = Some("2025-01-01".to_owned());
        request.topic = Some("cli".to_owned());
        let intent = QueryIntent::default();
        let queries = finalize_queries(
            &request,
            &intent,
            vec![QueryDraft::new(
                "logger language:Python stars:<1 archived:true fork:true pushed:<2020-01-01 topic:wrong",
                "test",
                vec![],
            )],
        );
        assert_eq!(
            queries[0].query,
            "logger language:Rust stars:>=100 pushed:>=2025-01-01 topic:cli archived:false fork:false"
        );
    }
}
