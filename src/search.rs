use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use chrono::{NaiveDate, Utc};

use crate::{
    expander::effective_language,
    rank::{rank_candidates, Candidate},
    GitHubProvider, QueryExpander, QueryFailure, RankingWeights, Repository, SearchError,
    SearchRequest, SearchResponse, SCHEMA_VERSION,
};

/// 搜索编排器：扩展查询、分页召回、按仓库 ID 去重、过滤和排序。
pub struct SearchEngine {
    provider: Arc<dyn GitHubProvider>,
    expander: Arc<dyn QueryExpander>,
    weights: RankingWeights,
    request_budget: Option<usize>,
    strict_language: bool,
}

impl SearchEngine {
    pub fn new(
        provider: Arc<dyn GitHubProvider>,
        expander: Arc<dyn QueryExpander>,
        weights: RankingWeights,
    ) -> Self {
        Self {
            provider,
            expander,
            weights,
            request_budget: None,
            strict_language: true,
        }
    }

    /// 单次搜索真实 GitHub API 请求预算上限，超过后主动停止剩余查询。
    pub fn with_request_budget(mut self, budget: Option<usize>) -> Self {
        self.request_budget = budget;
        self
    }

    /// 是否对自然语言推断出的语言也做本地硬性过滤；false 时仅显式 --language 硬过滤。
    pub fn with_strict_language(mut self, strict: bool) -> Self {
        self.strict_language = strict;
        self
    }

    pub async fn search(&self, mut request: SearchRequest) -> Result<SearchResponse, SearchError> {
        validate_request(&mut request)?;
        if self.request_budget == Some(0) {
            return Err(SearchError::InvalidInput(
                "request_budget 必须大于 0".to_owned(),
            ));
        }
        let mut expansion = self.expander.expand(&request).await?;
        // 宽松模式下不能先让 GitHub 过滤掉其他语言的仓库。
        let inferred = (!self.strict_language
            && request.language.is_none()
            && expansion.intent.languages.len() == 1)
            .then(|| format!("language:{}", expansion.intent.languages[0]));
        let relax_language = |q: &mut crate::ExpandedQuery| {
            if let Some(inferred) = &inferred {
                q.query = q
                    .query
                    .split_whitespace()
                    .filter(|part| !part.eq_ignore_ascii_case(inferred))
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        };
        expansion.queries.iter_mut().for_each(relax_language);
        if expansion.queries.is_empty() {
            return Err(SearchError::Provider(
                "查询扩展器未生成任何有效查询，未执行 GitHub 搜索".to_owned(),
            ));
        }
        let per_query_target = request.per_query_limit.unwrap_or_else(|| {
            if request.board_pairs {
                100
            } else {
                request.limit.saturating_mul(2).clamp(10, 100)
            }
        });
        // 板卡模式一次尽量取满一页，给后续文件树核对留出请求预算。
        // 大批量使用 100 条整页，避免每页 30 条时最后一页跨过 API 的 1000 条边界。
        let per_page = per_query_target.min(if request.board_pairs || per_query_target > 100 {
            100
        } else {
            30
        }) as u8;
        let budget = self.request_budget.unwrap_or(usize::MAX);
        let reserve = usize::from(request.board_pairs) + usize::from(request.deep_readme);
        let search_budget = budget.saturating_sub(reserve).max(1);
        let mut candidates: HashMap<u64, Candidate> = HashMap::new();
        let mut failures = Vec::new();
        let mut errors = Vec::new();
        let mut warnings = expansion.warnings.clone();
        let mut successful_queries = 0usize;
        let mut provider_incomplete = false;
        let mut api_calls = 0usize;
        let mut budget_exhausted = false;
        let mut circuit_tripped = false;

        // 先覆盖所有查询的首页，再轮流翻页。单条宽泛查询不会吃掉后续查询的预算。
        let count = expansion.queries.len();
        let mut pending: VecDeque<_> = (0..count).map(|i| (i, 1u32)).collect();
        while let Some((index, page_number)) = pending.pop_front() {
            if api_calls >= search_budget {
                budget_exhausted = true;
                break;
            }
            // 仅改写最后一条未执行的查询。保留小预算的原始计划，不追加请求。
            if count >= 5 && index + 1 == count && page_number == 1 && successful_queries >= 2 {
                let top: Vec<_> = candidates
                    .values()
                    .filter(|c| c.in_top(10))
                    .map(|c| &c.repository)
                    .filter(|r| {
                        matches_filters(r, &request, &expansion.intent, self.strict_language)
                    })
                    .collect();
                if let Some(mut next) = self.expander.follow_up(&request, &expansion, &top) {
                    relax_language(&mut next);
                    if !expansion
                        .queries
                        .iter()
                        .any(|q| q.query.eq_ignore_ascii_case(&next.query))
                    {
                        next.id.clone_from(&expansion.queries[index].id);
                        expansion.queries[index] = next;
                    }
                }
            }
            let query = &expansion.queries[index];
            api_calls += 1;
            match self
                .provider
                .search_repositories(&query.query, page_number, per_page)
                .await
            {
                Ok(page) => {
                    successful_queries += usize::from(page_number == 1);
                    if page.incomplete_results {
                        provider_incomplete = true;
                        warnings.push(format!(
                            "GitHub 将查询 {} 标记为 incomplete_results，结果可能不完整",
                            query.id
                        ));
                    }
                    let size = usize::from(per_page);
                    let offset = (page_number as usize - 1) * size;
                    let next = offset + size;
                    if page.items.len() >= size
                        && next < per_query_target
                        && (next as u64) < page.total_count
                    {
                        pending.push_back((index, page_number + 1));
                    }
                    for (index, repo) in page
                        .items
                        .into_iter()
                        .take(per_query_target - offset)
                        .enumerate()
                    {
                        candidates
                            .entry(repo.id)
                            .or_insert_with(|| Candidate::new(repo))
                            .add_query(query, offset + index + 1);
                    }
                }
                Err(error) => {
                    circuit_tripped = matches!(
                        error,
                        SearchError::RateLimited { .. } | SearchError::Authentication(_)
                    );
                    failures.push(QueryFailure {
                        query: query.query.clone(),
                        code: error.code().to_owned(),
                        message: error.to_string(),
                    });
                    errors.push(error);
                    if circuit_tripped {
                        break;
                    }
                }
            }
        }

        if successful_queries == 0 {
            return Err(select_primary_error(errors)
                .unwrap_or_else(|| SearchError::Provider("所有 GitHub 查询均失败".to_owned())));
        }
        if circuit_tripped {
            warnings.push(
                "触发 GitHub 限流或认证错误，已立即熔断剩余扩展查询以防加重限流；仅返回已获取的部分结果"
                    .to_owned(),
            );
        }
        if budget_exhausted {
            if let Some(budget) = self.request_budget {
                warnings.push(format!(
                    "本次预算 {budget} 次 API 请求，已停止剩余扩展查询以防限流"
                ));
            }
        }
        if !failures.is_empty() {
            warnings.push("部分扩展查询失败，结果不完整；请勿将本次结果视为全量搜索".to_owned());
        }

        let strict_language = self.strict_language;
        let candidates = candidates
            .into_values()
            .filter(|candidate| {
                matches_filters(
                    &candidate.repository,
                    &request,
                    &expansion.intent,
                    strict_language,
                )
            })
            .collect::<Vec<_>>();
        let total_candidates = candidates.len();
        let mut repositories = rank_candidates(
            candidates,
            successful_queries,
            &request,
            &expansion.intent,
            &self.weights,
            Utc::now(),
        );
        if request.board_pairs {
            let mut verified = Vec::new();
            let mut checked = 0;
            let remaining = budget.saturating_sub(api_calls);
            let reserve_readme = usize::from(request.deep_readme && remaining > 1);
            let check_limit = (remaining - reserve_readme).min(50);
            // 仅使用输入中明确指定的 EDA 格式，AI 扩写与 README 中提到的软件不作为约束。
            let formats: Vec<_> = [
                ("KiCad", &["kicad", "kicad_sch", "kicad_pcb"][..]),
                ("Altium", &["altium", "schdoc", "pcbdoc", "ad工程"][..]),
                ("EAGLE", &["eagle"][..]),
            ]
            .into_iter()
            .filter_map(|(format, names)| {
                let query = request.query.to_ascii_lowercase();
                names
                    .iter()
                    .any(|s| crate::rank::text_matches_term(&query, s))
                    .then_some(format)
            })
            .collect();
            if !circuit_tripped {
                for mut item in repositories.into_iter().take(check_limit) {
                    let name = &item.repository.full_name;
                    api_calls += 1;
                    checked += 1;
                    match self.provider.fetch_board_files(name).await {
                        Ok(Some(mut files)) => {
                            if files.truncated {
                                provider_incomplete = true;
                                warnings
                                    .push(format!("{name} 的文件树被 GitHub 截断，仅核对可见路径"));
                            }
                            if !formats.is_empty() {
                                files
                                    .pairs
                                    .retain(|pair| formats.contains(&pair.format.as_str()));
                            }
                            if files.pairs.is_empty() {
                                continue;
                            }
                            item.match_reasons.insert(
                                0,
                                format!(
                                    "默认分支同目录找到 {} 组原理图与 PCB 文件",
                                    files.pairs.len()
                                ),
                            );
                            item.board_pairs = files.pairs;
                            verified.push(item);
                            if verified.len() == request.limit {
                                break;
                            }
                        }
                        Ok(None) => {
                            provider_incomplete = true;
                            warnings.push(format!("无法获取 {name} 的文件树，已跳过"));
                        }
                        Err(err) => {
                            failures.push(QueryFailure {
                                query: format!("{name} 文件树"),
                                code: err.code().to_owned(),
                                message: err.to_string(),
                            });
                            if matches!(
                                err,
                                SearchError::RateLimited { .. } | SearchError::Authentication(_)
                            ) {
                                circuit_tripped = true;
                                warnings
                                    .push("文件树核对遇到限流或认证失败，已停止后续请求".into());
                                break;
                            }
                        }
                    }
                }
            }
            if verified.len() < request.limit && checked < total_candidates {
                budget_exhausted = true;
                warnings
                    .push("文件树核对受请求预算、单次 50 个上限或熔断限制，未检查全部候选".into());
            }
            warnings.push(format!("已请求核对 {checked}/{total_candidates} 个候选的文件树，只展示找到原理图和 PCB 路径的仓库。文件内容、版本对应和可制造性仍需复核。"));
            repositories = verified;
        }
        if request.deep_readme && !circuit_tripped && !repositories.is_empty() {
            let remaining = budget.saturating_sub(api_calls);
            let desired = request
                .readme_top_n
                .unwrap_or(3)
                .clamp(1, 8)
                .min(repositories.len());
            if remaining < desired {
                budget_exhausted = true;
                warnings.push(format!(
                    "请求预算不足，README 精排最多检查 {remaining} 个仓库"
                ));
            }
            apply_readme_rerank(
                &self.provider,
                &mut repositories,
                &expansion.intent,
                desired.min(remaining),
                &self.weights,
                &mut warnings,
            )
            .await;
        }
        repositories.truncate(request.limit);
        let returned_count = repositories.len();
        Ok(SearchResponse {
            schema_version: SCHEMA_VERSION.to_owned(),
            original_query: request.query,
            intent: expansion.intent,
            generated_queries: expansion.queries,
            repositories,
            returned_count,
            total_candidates,
            partial: !failures.is_empty()
                || provider_incomplete
                || budget_exhausted
                || circuit_tripped,
            warnings,
            failures,
        })
    }
}

fn validate_request(request: &mut SearchRequest) -> Result<(), SearchError> {
    request.query = request.query.trim().to_owned();
    if request.query.is_empty() {
        return Err(SearchError::InvalidInput("搜索需求不能为空".to_owned()));
    }
    if request.query.chars().count() > 500 {
        return Err(SearchError::InvalidInput(
            "搜索需求不能超过 500 个字符".to_owned(),
        ));
    }
    if !(1..=100).contains(&request.limit) {
        return Err(SearchError::InvalidInput(
            "--limit 必须在 1 到 100 之间".to_owned(),
        ));
    }
    if !(3..=8).contains(&request.max_queries) {
        return Err(SearchError::InvalidInput(
            "max_queries 必须在 3 到 8 之间".to_owned(),
        ));
    }
    if let Some(value) = request.per_query_limit {
        if !(1..=1000).contains(&value) {
            return Err(SearchError::InvalidInput(
                "per_query_limit 必须在 1 到 1000 之间".to_owned(),
            ));
        }
    }
    if let Some(n) = request.readme_top_n {
        if !(1..=20).contains(&n) {
            return Err(SearchError::InvalidInput(
                "readme_top_n 必须在 1 到 20 之间".to_owned(),
            ));
        }
    }
    if let Some(language) = &request.language {
        if !valid_qualifier_value(language, true) {
            return Err(SearchError::InvalidInput(
                "--language 只能包含字母、数字及 + # . _ -，且不能包含空白".to_owned(),
            ));
        }
    }
    if let Some(topic) = &request.topic {
        if !valid_qualifier_value(topic, false) {
            return Err(SearchError::InvalidInput(
                "--topic 只能包含字母、数字及 . _ -，且不能包含空白".to_owned(),
            ));
        }
    }
    if let Some(date) = &request.pushed_after {
        NaiveDate::parse_from_str(date, "%Y-%m-%d").map_err(|_| {
            SearchError::InvalidInput("--pushed-after 必须是 YYYY-MM-DD 格式的有效日期".to_owned())
        })?;
    }
    Ok(())
}

fn valid_qualifier_value(value: &str, allow_plus_hash: bool) -> bool {
    !value.is_empty()
        && value.chars().count() <= 50
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '.' | '_' | '-')
                || (allow_plus_hash && matches!(character, '+' | '#'))
        })
}

/// 可选 README 精排：对初排前 N 个候选读取真实 README 正文（走 GitHub Core 配额），
/// 仅用真实检出的核心术语命中做加分与重排。遇到限流/认证错误立即停止剩余 README 拉取，
/// 绝不返回伪造命中，也不丢弃已经完成的搜索结果。
async fn apply_readme_rerank(
    provider: &Arc<dyn GitHubProvider>,
    repositories: &mut [crate::RepositoryResult],
    intent: &crate::QueryIntent,
    n: usize,
    weights: &RankingWeights,
    warnings: &mut Vec<String>,
) {
    if n == 0 {
        return;
    }

    let core_terms: Vec<Vec<&str>> = if intent.concepts.is_empty() {
        intent
            .english_terms
            .iter()
            .chain(&intent.domains)
            .filter(|s| s.trim().chars().count() >= 2)
            .take(12)
            .map(|s| vec![s.as_str()])
            .collect()
    } else {
        intent
            .concepts
            .iter()
            .take(12)
            .map(|c| {
                std::iter::once(&c.term)
                    .chain(&c.variants)
                    .map(String::as_str)
                    .collect()
            })
            .collect()
    };
    if core_terms.is_empty() {
        warnings.push("README 精排未提取到可用的核心术语，已跳过正文拉取".to_owned());
        return;
    }

    let mut read_ok = 0usize;
    let mut boosted = 0usize;
    let mut stopped_note: Option<String> = None;

    for item in repositories.iter_mut().take(n) {
        match provider.fetch_readme_text(&item.repository.full_name).await {
            Ok(Some(text)) => {
                read_ok += 1;
                let hits: Vec<&str> = core_terms
                    .iter()
                    .filter_map(|terms| {
                        terms
                            .iter()
                            .copied()
                            .find(|t| crate::rank::text_matches_term(&text, t))
                    })
                    .take(6)
                    .collect();
                if !hits.is_empty() {
                    let bonus = weights.readme_deep_match * (hits.len().min(4) as f64);
                    item.score_breakdown.text_relevance =
                        round2(item.score_breakdown.text_relevance + bonus);
                    item.score_breakdown.total = round2(item.score_breakdown.total + bonus);
                    item.score = item.score_breakdown.total;
                    item.match_reasons.push(format!(
                        "README 正文命中核心术语：{}（精排 +{bonus:.1}）",
                        hits.join("、")
                    ));
                    boosted += 1;
                }
            }
            Ok(None) => {}
            Err(err @ (SearchError::RateLimited { .. } | SearchError::Authentication(_))) => {
                let kind = if matches!(err, SearchError::RateLimited { .. }) {
                    "限流"
                } else {
                    "认证失败"
                };
                stopped_note = Some(format!(
                    "README 精排中途遇到{kind}错误（{err}），已立即停止剩余 README 拉取以保护配额与凭证。已完成的搜索结果保留（注意：后续搜索可能短暂处于本地冷却期）。"
                ));
                break;
            }
            Err(_) => {
                // 单个仓库 README 网络/服务端临时错误：跳过该仓库加分，不伪造命中。
            }
        }
    }

    // 只在前 N 个做过 README 检查的候选内部按新分数重排（保持未检查候选不被挤占公平性）。
    repositories[..n].sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.repository.stars.cmp(&a.repository.stars))
            .then_with(|| a.repository.full_name.cmp(&b.repository.full_name))
    });

    warnings.push(format!(
        "README 正文精排（Core API 配额）：对初排前 {n} 个候选拉取 README，成功读取 {read_ok} 个，{boosted} 个凭真实正文术语证据获得加权"
    ));
    if let Some(note) = stopped_note {
        warnings.push(note);
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn matches_filters(
    repository: &Repository,
    request: &SearchRequest,
    intent: &crate::QueryIntent,
    strict_language: bool,
) -> bool {
    if repository.archived && !request.include_archived {
        return false;
    }
    if repository.fork && !request.include_forks {
        return false;
    }
    if request
        .min_stars
        .is_some_and(|minimum| repository.stars < minimum)
    {
        return false;
    }
    let language_filter = if request.language.is_some() || strict_language {
        effective_language(request, intent)
    } else {
        None
    };
    if let Some(language) = language_filter {
        if !repository
            .language
            .as_deref()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(&language))
        {
            return false;
        }
    }
    if let Some(topic) = &request.topic {
        if !repository
            .topics
            .iter()
            .any(|actual| actual.eq_ignore_ascii_case(topic))
        {
            return false;
        }
    }
    if let Some(date) = &request.pushed_after {
        let Ok(required) = NaiveDate::parse_from_str(date, "%Y-%m-%d") else {
            return false;
        };
        if !repository
            .pushed_at
            .is_some_and(|pushed| pushed.date_naive() >= required)
        {
            return false;
        }
    }
    true
}

fn select_primary_error(errors: Vec<SearchError>) -> Option<SearchError> {
    errors.into_iter().min_by_key(|error| match error {
        SearchError::RateLimited { .. } => 0,
        SearchError::Authentication(_) => 1,
        SearchError::Network(_) => 2,
        SearchError::Api { .. } => 3,
        _ => 4,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> Repository {
        Repository {
            id: 1,
            full_name: "acme/tool".to_owned(),
            html_url: "https://github.com/acme/tool".to_owned(),
            description: None,
            stars: 100,
            forks: 10,
            language: Some("Rust".to_owned()),
            updated_at: Utc::now(),
            pushed_at: Some(Utc::now()),
            archived: false,
            fork: false,
            license: Some("MIT".to_owned()),
            topics: vec!["cli".to_owned()],
        }
    }

    #[test]
    fn post_filters_enforce_explicit_constraints() {
        let mut request = SearchRequest::new("tool");
        request.language = Some("Rust".to_owned());
        request.min_stars = Some(50);
        request.topic = Some("cli".to_owned());
        request.pushed_after = Some("2020-01-01".to_owned());
        let intent = crate::QueryIntent::default();
        assert!(matches_filters(&repository(), &request, &intent, true));
        let mut wrong = repository();
        wrong.stars = 49;
        assert!(!matches_filters(&wrong, &request, &intent, true));
        let mut wrong = repository();
        wrong.topics.clear();
        assert!(!matches_filters(&wrong, &request, &intent, true));
    }

    #[test]
    fn rejects_invalid_dates_and_limits() {
        let mut request = SearchRequest::new("test");
        request.pushed_after = Some("2025-02-30".to_owned());
        assert!(validate_request(&mut request).is_err());
        let mut request = SearchRequest::new("test");
        request.limit = 0;
        assert!(validate_request(&mut request).is_err());
    }
}
