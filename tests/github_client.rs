use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use gh_scout::{GitHubClient, GitHubProvider, SearchError};
use serde_json::json;
use wiremock::{
    matchers::{header, method, path, query_param},
    Mock, MockServer, Request, Respond, ResponseTemplate,
};

#[tokio::test]
async fn sends_github_headers_and_parses_repository() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .and(query_param("q", "serial language:Rust"))
        .and(query_param("page", "1"))
        .and(query_param("per_page", "1"))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("x-github-api-version", "2022-11-28"))
        .and(header("authorization", "Bearer test-token"))
        .and(header("user-agent", "gh-scout/0.1.0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 1,
            "incomplete_results": false,
            "items": [{
                "id": 42,
                "full_name": "acme/serial",
                "html_url": "https://github.com/acme/serial",
                "description": "serial monitor",
                "stargazers_count": 123,
                "forks_count": 12,
                "language": "Rust",
                "updated_at": "2026-01-01T00:00:00Z",
                "pushed_at": "2026-01-02T00:00:00Z",
                "archived": false,
                "fork": false,
                "license": {"spdx_id": "MIT"},
                "topics": ["serial", "uart"]
            }]
        })))
        .mount(&server)
        .await;
    let client = GitHubClient::with_options(
        Some("test-token".to_owned()),
        server.uri(),
        Duration::from_secs(5),
        0,
    )
    .expect("client");
    let page = client
        .search_repositories("serial language:Rust", 1, 1)
        .await
        .expect("search");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, 42);
    assert_eq!(page.items[0].stars, 123);
    assert_eq!(page.items[0].license.as_deref(), Some("MIT"));
}

#[tokio::test]
async fn maps_rate_limit_to_actionable_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", "4102444800")
                .set_body_json(json!({"message": "API rate limit exceeded"})),
        )
        .mount(&server)
        .await;
    let client = client(&server, 0);
    let error = client
        .search_repositories("serial", 1, 1)
        .await
        .expect_err("rate limit");
    match error {
        SearchError::RateLimited { message, reset_at } => {
            assert!(message.contains("GITHUB_TOKEN"));
            assert!(reset_at.is_some());
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn maps_authentication_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"message": "Bad credentials"})),
        )
        .mount(&server)
        .await;
    let error = client(&server, 0)
        .search_repositories("serial", 1, 1)
        .await
        .expect_err("authentication");
    assert_eq!(error.code(), "authentication_error");
    assert_eq!(error.exit_code(), 5);
}

struct FlakyResponder {
    calls: Arc<AtomicUsize>,
}

impl Respond for FlakyResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            ResponseTemplate::new(500)
        } else {
            ResponseTemplate::new(200).set_body_json(json!({
                "total_count": 0,
                "incomplete_results": false,
                "items": []
            }))
        }
    }
}

#[tokio::test]
async fn retries_temporary_server_errors() {
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(FlakyResponder {
            calls: calls.clone(),
        })
        .mount(&server)
        .await;
    let page = client(&server, 1)
        .search_repositories("serial", 1, 1)
        .await
        .expect("retry succeeds");
    assert!(page.items.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

fn client(server: &MockServer, retries: usize) -> GitHubClient {
    GitHubClient::with_options(None, server.uri(), Duration::from_secs(5), retries).expect("client")
}

#[tokio::test]
async fn file_tree_checks_regular_nonempty_files_and_shares_guard_cache() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/card/git/trees/HEAD"))
        .and(wiremock::matchers::query_param("recursive", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "truncated":true, "tree":[
                {"mode":"040000","path":"hw"},
                {"mode":"100644","path":"hw/card.kicad_sch","size":12},
                {"mode":"100644","path":"hw/card.kicad_pcb","size":34},
                {"mode":"120000","path":"link.sch","size":8},
                {"mode":"100644","path":"link.brd","size":10},
                {"mode":"100644","path":"empty.sch","size":0},
                {"mode":"100644","path":"empty.brd","size":11}
            ]
        })))
        .expect(2)
        .mount(&server)
        .await;
    let guard = gh_scout::GovernedProvider::new(
        Arc::new(client(&server, 0)),
        gh_scout::GuardConfig {
            min_interval_ms: 0,
            ..Default::default()
        },
    );
    for _ in 0..2 {
        let tree = guard.fetch_board_files("acme/card").await.unwrap().unwrap();
        assert!(tree.truncated);
        assert_eq!(tree.pairs.len(), 1);
        assert!(tree.pairs[0].schematic_url.ends_with("/hw/card.kicad_sch"));
    }
    assert_eq!(guard.stats().cache_hits, 1);
    guard.clear_cache();
    assert!(guard
        .fetch_board_files("acme/card")
        .await
        .unwrap()
        .is_some());
    assert!(guard.fetch_board_files("acme/..").await.is_err());
}

#[tokio::test]
async fn readme_fetch_handles_raw_text_404_invalid_name_and_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/serial/readme"))
        .and(wiremock::matchers::header(
            "accept",
            "application/vnd.github.raw+json",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/plain; charset=utf-8")
                .set_body_string("# Serial Monitor\n\nSupports FPGA and baud rate configuration."),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/empty/readme"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/limited/readme"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .set_body_json(serde_json::json!({"message": "API rate limit exceeded"})),
        )
        .mount(&server)
        .await;

    let client = client(&server, 0);
    let text = client
        .fetch_readme_text("acme/serial")
        .await
        .expect("readme ok")
        .expect("readme present");
    assert!(text.contains("FPGA"));
    assert!(client
        .fetch_readme_text("acme/empty")
        .await
        .expect("404 ok")
        .is_none());

    let bad = client.fetch_readme_text("../escape").await.unwrap_err();
    assert!(matches!(bad, gh_scout::SearchError::InvalidInput(_)));

    let limited = client.fetch_readme_text("acme/limited").await.unwrap_err();
    assert!(matches!(limited, gh_scout::SearchError::RateLimited { .. }));
}
