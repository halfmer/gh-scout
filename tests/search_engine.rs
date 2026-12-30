use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use gh_scout::{
    GitHubProvider, OfflineExpander, RankingWeights, Repository, SearchEngine, SearchError,
    SearchPage, SearchRequest,
};

#[derive(Debug)]
struct MockProvider {
    items: Vec<Repository>,
    calls: Mutex<Vec<(String, u32, u8)>>,
}

#[async_trait]
impl GitHubProvider for MockProvider {
    async fn search_repositories(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        self.calls
            .lock()
            .expect("calls")
            .push((query.to_owned(), page, per_page));
        Ok(SearchPage {
            total_count: self.items.len() as u64,
            incomplete_results: false,
            items: if page == 1 {
                self.items.clone()
            } else {
                vec![]
            },
        })
    }
}

#[test]
fn repository_fixture_is_valid() {
    assert_eq!(repository(1, "acme/serial").id, 1);
}

#[tokio::test]
async fn deduplicates_repositories_and_keeps_all_query_hits() {
    let provider = Arc::new(MockProvider {
        items: vec![repository(1, "acme/serial"), repository(2, "acme/other")],
        calls: Mutex::new(vec![]),
    });
    let engine = SearchEngine::new(
        provider.clone(),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let mut request = SearchRequest::new("serial port debugging tool");
    request.per_query_limit = Some(2);
    let response = engine.search(request).await.expect("search");
    assert_eq!(response.total_candidates, 2);
    assert_eq!(
        response.generated_queries.len(),
        provider.calls.lock().expect("calls").len()
    );
    let serial = response
        .repositories
        .iter()
        .find(|result| result.repository.id == 1)
        .expect("serial repository");
    assert_eq!(
        serial.matched_queries.len(),
        response.generated_queries.len()
    );
}

#[derive(Debug)]
struct PagedProvider {
    calls: Mutex<Vec<u32>>,
}

#[async_trait]
impl GitHubProvider for PagedProvider {
    async fn search_repositories(
        &self,
        _query: &str,
        page: u32,
        per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        self.calls.lock().expect("calls").push(page);
        if page > 3 {
            return Ok(SearchPage {
                total_count: 200,
                incomplete_results: false,
                items: vec![],
            });
        }
        let start = (page as u64 - 1) * per_page as u64 + 1;
        Ok(SearchPage {
            total_count: 200,
            incomplete_results: false,
            items: (start..start + per_page as u64)
                .map(|id| repository(id, &format!("acme/tool-{id}")))
                .collect(),
        })
    }
}

#[tokio::test]
async fn follows_pagination_until_target_or_empty_page() {
    let provider = Arc::new(PagedProvider {
        calls: Mutex::new(vec![]),
    });
    let engine = SearchEngine::new(
        provider.clone(),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let mut request = SearchRequest::new("serial port");
    // 目标 40 条、每页 30 条：需要请求第 2 页，达到 40 条目标后不再请求第 3 页。
    request.per_query_limit = Some(40);
    let response = engine.search(request).await.expect("paged search");
    assert_eq!(response.total_candidates, 40);
    let calls = provider.calls.lock().expect("calls");
    assert!(calls
        .iter()
        .take(response.generated_queries.len())
        .all(|&p| p == 1));
    assert!(calls.contains(&1));
    assert!(calls.contains(&2));
    assert!(!calls.contains(&3));
}

#[tokio::test]
async fn page_budget_favors_different_queries_and_only_scores_successful_lists() {
    let provider = Arc::new(PagedProvider {
        calls: Mutex::new(vec![]),
    });
    let engine = SearchEngine::new(
        provider.clone(),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    )
    .with_request_budget(Some(2));
    let mut req = SearchRequest::new("串口调试工具");
    req.limit = 30;
    req.per_query_limit = Some(90);
    let response = engine.search(req).await.unwrap();
    assert_eq!(*provider.calls.lock().unwrap(), [1, 1]);
    assert!(response.partial);
    assert_eq!(response.total_candidates, 30);
    assert_eq!(response.repositories[0].matched_queries.len(), 2);
    // 两组均为 in:name,description,readme。权重 0.85，首位得分应为 8 * 0.85。
    let first = response
        .repositories
        .iter()
        .find(|r| r.repository.id == 1)
        .unwrap();
    assert!(response
        .repositories
        .iter()
        .all(|r| r.score_breakdown.rank_fusion > 4.5));
    assert_eq!(first.score_breakdown.rank_fusion, 6.8);
}

#[tokio::test]
async fn empty_first_pages_relax_only_the_final_query_and_keep_explicit_filters() {
    let provider = Arc::new(MockProvider {
        items: vec![],
        calls: Mutex::new(vec![]),
    });
    let engine = SearchEngine::new(
        provider.clone(),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let mut req = SearchRequest::new("FPGA 图像处理");
    req.min_stars = Some(5);
    req.language = Some("Verilog".into());
    let result = engine.search(req.clone()).await.unwrap();
    assert_eq!(result.returned_count, 0);
    assert!(!result.partial);
    assert_eq!(provider.calls.lock().unwrap().len(), 6);
    let last = result.generated_queries.last().unwrap();
    assert_eq!(
        last.query,
        "FPGA in:name,description,readme language:Verilog stars:>=5 archived:false fork:false"
    );
    assert!(last.strategy.contains("放宽至主需求"));
    req.topic = Some("fpga".into());
    let fixed = engine.search(req).await.unwrap();
    assert!(fixed
        .generated_queries
        .iter()
        .all(|q| q.query.contains("topic:fpga") && !q.strategy.contains("放宽至主需求")));
}

#[tokio::test]
async fn feedback_requires_independent_owners_and_preserves_controls() {
    for (owner, expected) in [("alice", false), ("bob", true)] {
        let mut items = vec![
            repository(1, "alice/esp32-s3-display"),
            repository(2, &format!("{owner}/display")),
        ];
        for repo in &mut items {
            repo.description = Some("ESP32-S3 e-ink weather station".into());
            repo.topics = vec![
                "esp32".into(),
                "open-meteo".into(),
                "invalid topic:injected".into(),
            ];
        }
        let provider = Arc::new(MockProvider {
            items,
            calls: Mutex::new(vec![]),
        });
        let engine = SearchEngine::new(
            provider.clone(),
            Arc::new(OfflineExpander::default()),
            RankingWeights::default(),
        )
        .with_request_budget(Some(6));
        let mut req = SearchRequest::new("ESP32-S3 墨水屏天气站");
        req.min_stars = Some(20);
        let result = engine.search(req).await.unwrap();
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 6);
        assert!(!result.partial);
        let q = result.generated_queries.last().unwrap();
        assert_eq!(q.id, "q6");
        assert_eq!(calls.last().unwrap().0, q.query);
        assert_eq!(q.query.contains("topic:open-meteo"), expected);
        assert!(q.query.ends_with("stars:>=20 archived:false fork:false"));
        if expected {
            assert!(q.query.contains("ESP32-S3 \"weather station\""));
            assert!(q.strategy.contains("首页反馈"));
        }
    }
}

#[tokio::test]
async fn soft_language_filter_reaches_github_and_explicit_language_stays_hard() {
    let provider = Arc::new(MockProvider {
        items: vec![repository(1, "acme/serial")],
        calls: Mutex::new(vec![]),
    });
    let engine = SearchEngine::new(
        provider,
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    )
    .with_strict_language(false);
    let mut request = SearchRequest::new("Python 串口工具");
    let r = engine.search(request.clone()).await.unwrap();
    assert_eq!(r.returned_count, 1);
    assert!(r
        .generated_queries
        .iter()
        .all(|q| !q.query.contains("language:")));
    request.language = Some("Python".into());
    let r = engine.search(request).await.unwrap();
    assert_eq!(r.returned_count, 0);
    assert!(r
        .generated_queries
        .iter()
        .all(|q| q.query.contains("language:Python")));
}

#[tokio::test]
async fn bilingual_full_coverage_beats_popular_partial_matches_and_repeated_synonyms() {
    let mut items = vec![
        repository(1, "acme/portable"),
        repository(2, "acme/collection"),
        repository(3, "acme/station"),
    ];
    items[0].description = Some("ESP32-S3 ESP32S3 ESP32 S3".into());
    items[0].stars = 100_000;
    items[1].description = Some("ESP32-S3 e-paper e-ink epaper 墨水屏".into());
    items[2].description = Some("ESP32-S3 电子墨水屏天气站".into());
    items[2].stars = 3;
    let engine = SearchEngine::new(
        Arc::new(MockProvider {
            items,
            calls: Mutex::new(vec![]),
        }),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let result = engine
        .search(SearchRequest::new("ESP32-S3 墨水屏天气站"))
        .await
        .unwrap();
    assert_eq!(result.repositories[0].repository.id, 3);
    for repo in result.repositories {
        let hits = format!("命中 {}/3 个概念", repo.repository.id);
        assert!(repo
            .match_reasons
            .iter()
            .any(|reason| reason.contains(&hits)));
    }
}

#[derive(Debug)]
struct AlwaysRateLimited;

#[async_trait]
impl GitHubProvider for AlwaysRateLimited {
    async fn search_repositories(
        &self,
        _query: &str,
        _page: u32,
        _per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        Err(SearchError::RateLimited {
            message: "test rate limit".to_owned(),
            reset_at: None,
        })
    }
}

#[tokio::test]
async fn total_failure_is_an_error_not_an_empty_result() {
    let engine = SearchEngine::new(
        Arc::new(AlwaysRateLimited),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let error = engine
        .search(SearchRequest::new("serial port"))
        .await
        .expect_err("must fail");
    assert!(matches!(error, SearchError::RateLimited { .. }));
}

#[derive(Debug)]
struct PartiallyFailingProvider;

#[async_trait]
impl GitHubProvider for PartiallyFailingProvider {
    async fn search_repositories(
        &self,
        query: &str,
        _page: u32,
        _per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        if query.split_whitespace().any(|part| part == "in:name") {
            return Err(SearchError::Network("mock partial failure".to_owned()));
        }
        Ok(SearchPage {
            total_count: 1,
            incomplete_results: false,
            items: vec![repository(9, "acme/partial")],
        })
    }
}

#[tokio::test]
async fn partial_failure_is_explicit_in_response() {
    let engine = SearchEngine::new(
        Arc::new(PartiallyFailingProvider),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let mut request = SearchRequest::new("serial port");
    request.per_query_limit = Some(1);
    let response = engine.search(request).await.expect("partial response");
    assert!(response.partial);
    assert!(!response.failures.is_empty());
    assert!(!response.repositories.is_empty());
    assert!(response
        .warnings
        .iter()
        .any(|warning| warning.contains("结果不完整")));
}

fn repository(id: u64, full_name: &str) -> Repository {
    let now = Utc::now();
    Repository {
        id,
        full_name: full_name.to_owned(),
        html_url: format!("https://github.com/{full_name}"),
        description: Some("serial port monitor".to_owned()),
        stars: 100 * id,
        forks: id,
        language: Some("Rust".to_owned()),
        updated_at: now,
        pushed_at: Some(now),
        archived: false,
        fork: false,
        license: Some("MIT".to_owned()),
        topics: vec!["serial".to_owned()],
    }
}

struct ReadmeRerankMock {
    readme_calls: Mutex<Vec<String>>,
    limit_on_readme: bool,
}

#[derive(Default)]
struct BoardMock {
    checked: Mutex<Vec<String>>,
    rate_limit: bool,
}

#[async_trait]
impl GitHubProvider for BoardMock {
    async fn search_repositories(&self, _: &str, _: u32, _: u8) -> Result<SearchPage, SearchError> {
        let mut card = repository(1, "acme/m2-fpga-accelerator");
        card.description = Some("Artix-7 PCIe accelerator board".into());
        let mut adapter = repository(2, "acme/pcie-adapter");
        adapter.description = Some("KiCad schematic PCB layout adapter".into());
        let mut driver = repository(3, "acme/fpga-driver");
        driver.description = Some("PCIe FPGA driver".into());
        driver.stars = 100_000;
        Ok(SearchPage {
            total_count: 3,
            items: vec![driver, adapter, card],
            ..Default::default()
        })
    }

    async fn fetch_board_files(
        &self,
        name: &str,
    ) -> Result<Option<gh_scout::BoardFiles>, SearchError> {
        let mut checked = self.checked.lock().unwrap();
        checked.push(name.into());
        if self.rate_limit && checked.len() == 2 {
            return Err(SearchError::RateLimited {
                message: "rate limit".into(),
                reset_at: None,
            });
        }
        let pcb = if name.ends_with("accelerator") {
            "card.kicad_pcb"
        } else {
            "layout.png"
        };
        Ok(Some(gh_scout::BoardFiles::from_paths(
            name,
            ["card.kicad_sch", pcb],
            false,
        )))
    }
}

#[tokio::test]
async fn board_mode_prefers_the_card_and_never_invents_file_evidence() {
    let provider = Arc::new(BoardMock::default());
    let engine = SearchEngine::new(
        provider.clone(),
        Arc::new(OfflineExpander::default()),
        RankingWeights::default(),
    );
    let mut req = SearchRequest::new("FPGA 加速卡 PCB原理图和画板");
    let result = engine.search(req.clone()).await.unwrap();
    assert_eq!(result.repositories[0].repository.id, 1);
    assert!(provider.checked.lock().unwrap().is_empty());
    assert!(result.repositories.iter().all(|r| r.board_pairs.is_empty()));
    req.board_pairs = true;
    let result = engine.search(req).await.unwrap();
    assert_eq!(result.total_candidates, 3);
    assert_eq!(result.returned_count, 1);
    assert_eq!(result.repositories[0].board_pairs[0].format, "KiCad");
    assert!(!result.partial);
}

#[tokio::test]
async fn file_verification_obeys_budget_and_stops_on_rate_limit() {
    for (rate_limit, budget, expected) in [(true, 10, 2), (false, 4, 1)] {
        let provider = Arc::new(BoardMock {
            rate_limit,
            ..Default::default()
        });
        let engine = SearchEngine::new(
            provider.clone(),
            Arc::new(OfflineExpander::default()),
            RankingWeights::default(),
        )
        .with_request_budget(Some(budget));
        let mut req = SearchRequest::new("FPGA accelerator card");
        req.max_queries = 3;
        req.board_pairs = true;
        let result = engine.search(req).await.unwrap();
        assert!(result.partial);
        assert_eq!(result.returned_count, 1);
        assert_eq!(provider.checked.lock().unwrap().len(), expected);
        assert_eq!(result.failures.len(), usize::from(rate_limit));
    }
}

#[async_trait]
impl GitHubProvider for ReadmeRerankMock {
    async fn search_repositories(
        &self,
        _query: &str,
        _page: u32,
        _per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        Ok(SearchPage {
            total_count: 2,
            incomplete_results: false,
            // id=2 stars=200 初排更靠前；id=1 stars=100 初排靠后。
            items: vec![
                repository(2, "acme/serial-plain"),
                repository(1, "acme/serial-full-readme"),
            ],
        })
    }

    async fn fetch_readme_text(&self, full_name: &str) -> Result<Option<String>, SearchError> {
        let mut calls = self.readme_calls.lock().unwrap();
        calls.push(full_name.to_owned());
        if self.limit_on_readme {
            return Err(SearchError::RateLimited {
                message: "core rate limit".to_owned(),
                reset_at: None,
            });
        }
        if full_name.contains("full-readme") {
            Ok(Some(
                "# Full Readme\nThis serial port monitor supports baud rate auto detection and logging."
                    .to_owned(),
            ))
        } else {
            Ok(Some("# Plain\nNothing special in overview.".to_owned()))
        }
    }
}

#[tokio::test]
async fn deep_readme_rerank_uses_only_real_readme_evidence() {
    let provider = Arc::new(ReadmeRerankMock {
        readme_calls: Mutex::new(Vec::new()),
        limit_on_readme: false,
    });
    let expander = Arc::new(OfflineExpander::default());
    let engine = SearchEngine::new(provider.clone(), expander, RankingWeights::default())
        .with_request_budget(Some(10));
    let mut request = SearchRequest::new("串口监视工具");
    request.max_queries = 3;
    request.limit = 2;
    request.deep_readme = true;
    request.readme_top_n = Some(2);

    let response = engine.search(request).await.expect("search ok");
    assert_eq!(response.repositories.len(), 2);
    assert_eq!(
        response.repositories[0].repository.full_name,
        "acme/serial-full-readme"
    );
    assert!(response.repositories[0]
        .match_reasons
        .iter()
        .any(|m| m.contains("README 正文命中核心术语")));
    assert!(!response.repositories[1]
        .match_reasons
        .iter()
        .any(|m| m.contains("README 正文命中")));
    assert_eq!(provider.readme_calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn deep_readme_rerank_stops_immediately_on_rate_limit_without_fabricating() {
    let provider = Arc::new(ReadmeRerankMock {
        readme_calls: Mutex::new(Vec::new()),
        limit_on_readme: true,
    });
    let expander = Arc::new(OfflineExpander::default());
    let engine = SearchEngine::new(provider.clone(), expander, RankingWeights::default())
        .with_request_budget(Some(10));
    let mut request = SearchRequest::new("串口监视工具");
    request.max_queries = 3;
    request.limit = 2;
    request.deep_readme = true;
    request.readme_top_n = Some(2);

    let response = engine.search(request).await.expect("search still succeeds");
    assert_eq!(response.repositories.len(), 2);
    assert_eq!(
        provider.readme_calls.lock().unwrap().len(),
        1,
        "README 首次遇到限流后必须立即停止剩余 README 拉取"
    );
    assert!(response
        .warnings
        .iter()
        .any(|w| w.contains("README 精排中途遇到限流")));
    for repo in &response.repositories {
        assert!(!repo
            .match_reasons
            .iter()
            .any(|m| m.contains("README 正文命中")));
    }
}
