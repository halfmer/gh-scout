use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use async_trait::async_trait;
use gh_scout::{
    gui, AppConfig, GhScoutService, GitHubProvider, OfflineExpander, QueryExpander, Repository,
    SearchError, SearchPage,
};
use serde_json::json;
use tokio::sync::oneshot;

struct MockGitHub {
    calls: AtomicUsize,
}

#[async_trait]
impl GitHubProvider for MockGitHub {
    async fn search_repositories(
        &self,
        _query: &str,
        _page: u32,
        _per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let now = chrono::Utc::now();
        Ok(SearchPage {
            total_count: 1,
            incomplete_results: false,
            items: vec![Repository {
                id: 100 + n as u64,
                full_name: "acme/serial-studio".to_owned(),
                html_url: "https://github.com/acme/serial-studio".to_owned(),
                description: Some("Serial terminal GUI monitor tool".to_owned()),
                stars: 250,
                forks: 30,
                language: Some("Rust".to_owned()),
                updated_at: now,
                pushed_at: Some(now),
                archived: false,
                fork: false,
                license: Some("MIT".to_owned()),
                topics: vec!["serial-port".to_owned(), "gui".to_owned()],
            }],
        })
    }
}

async fn spawn_test_server() -> (String, oneshot::Sender<()>, Arc<MockGitHub>) {
    let config = AppConfig {
        guard: gh_scout::GuardConfig {
            min_interval_ms: 0,
            cache_ttl_seconds: 60,
            mcp_min_interval_ms: 0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mock = Arc::new(MockGitHub {
        calls: AtomicUsize::new(0),
    });
    let expander: Arc<dyn QueryExpander> = Arc::new(OfflineExpander::default());
    let service = GhScoutService::with_provider(config, mock.clone(), expander);

    let listener = gui::bind_loopback(0).await.expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = gui::serve_until(listener, service, rx).await;
    });
    (format!("http://127.0.0.1:{port}"), tx, mock)
}

#[tokio::test]
async fn serves_frontend_and_guards_api_with_csrf_and_cache() {
    let (base, shutdown, mock) = spawn_test_server().await;
    let client = reqwest::Client::new();

    // 静态前端资源可访问，并带安全响应头
    let index_resp = client.get(format!("{base}/")).send().await.expect("index");
    assert_eq!(index_resp.status(), 200);
    assert!(index_resp.headers().contains_key("content-security-policy"));
    let html = index_resp.text().await.expect("html");
    assert!(html.contains("gh-scout"));
    assert!(html.contains("MCP 与 AI 限制"));
    assert!(html.contains("boardPairsInput"));
    let catalog: serde_json::Value = client
        .get(format!("{base}/api/board-catalog"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let repos = catalog["repositories"].as_array().unwrap();
    assert!(!repos.is_empty());
    for repo in repos {
        let pairs = repo["board_pairs"].as_array().unwrap();
        assert!(!pairs.is_empty());
        for pair in pairs {
            for field in ["schematic_url", "pcb_url"] {
                assert!(pair[field]
                    .as_str()
                    .unwrap()
                    .starts_with("https://github.com/"));
            }
        }
    }

    assert_eq!(
        client
            .get(format!("{base}/style.css"))
            .send()
            .await
            .expect("css")
            .status(),
        200
    );
    assert_eq!(
        client
            .get(format!("{base}/app.js"))
            .send()
            .await
            .expect("js")
            .status(),
        200
    );

    // 缺少 x-gh-scout 自定义头的写请求被拒绝（CSRF 防护）
    let csrf_resp = client
        .post(format!("{base}/api/search"))
        .json(&json!({"query": "串口调试工具"}))
        .send()
        .await
        .expect("csrf post");
    assert_eq!(csrf_resp.status(), 403);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);

    // Host 伪造被拒绝（DNS rebinding 防护）
    let host_resp = client
        .get(format!("{base}/"))
        .header("host", "evil.example.com")
        .send()
        .await
        .expect("host header");
    assert_eq!(host_resp.status(), 403);

    // 合法搜索请求：返回稳定 schema_version 与真实匹配理由
    let first = client
        .post(format!("{base}/api/search"))
        .header("x-gh-scout", "1")
        .json(&json!({"query": "找一个 Rust 编写的串口调试工具", "limit": 5, "max_queries": 3}))
        .send()
        .await
        .expect("search post");
    assert_eq!(first.status(), 200);
    let first_json: serde_json::Value = first.json().await.expect("json");
    assert_eq!(first_json["schema_version"], "1.0");
    assert!(first_json["returned_count"].as_u64().unwrap_or(0) > 0);
    let calls_after_first = mock.calls.load(Ordering::SeqCst);
    assert!(calls_after_first > 0);

    // 相同请求命中缓存，不再产生新的上游调用
    let second = client
        .post(format!("{base}/api/search"))
        .header("x-gh-scout", "1")
        .json(&json!({"query": "找一个 Rust 编写的串口调试工具", "limit": 5, "max_queries": 3}))
        .send()
        .await
        .expect("cached post");
    assert_eq!(second.status(), 200);
    assert_eq!(mock.calls.load(Ordering::SeqCst), calls_after_first);

    // 参数非法返回 400 JSON，不 panic
    let bad_limit = client
        .post(format!("{base}/api/search"))
        .header("x-gh-scout", "1")
        .json(&json!({"query": "serial", "limit": 500}))
        .send()
        .await
        .expect("bad limit");
    assert_eq!(bad_limit.status(), 400);
    let bad_json: serde_json::Value = bad_limit.json().await.expect("err json");
    assert_eq!(bad_json["error"]["code"], "invalid_input");

    // 更新护栏配置与读取状态
    let guard = json!({
        "min_interval_ms": 100,
        "cache_ttl_seconds": 120,
        "max_requests_per_search": 8,
        "rate_limit_cooldown_seconds": 60,
        "ai_cooldown_seconds": 120,
        "mcp_max_limit": 10,
        "mcp_max_queries": 3,
        "mcp_min_interval_ms": 1000
    });
    let bad_guard = {
        let mut g = guard.clone();
        g["mcp_max_queries"] = json!(1);
        g
    };
    assert_eq!(
        client
            .post(format!("{base}/api/config"))
            .header("x-gh-scout", "1")
            .json(&json!({"guard": bad_guard}))
            .send()
            .await
            .expect("bad guard")
            .status(),
        400
    );
    let ok_guard = client
        .post(format!("{base}/api/config"))
        .header("x-gh-scout", "1")
        .json(&json!({"guard": guard, "strict_language_default": true}))
        .send()
        .await
        .expect("ok guard");
    assert_eq!(ok_guard.status(), 200);

    // 周榜 API 返回统计卡片数据与 Markdown
    let weekly = client
        .post(format!("{base}/api/weekly"))
        .header("x-gh-scout", "1")
        .json(&json!({"category": "rust", "limit": 5}))
        .send()
        .await
        .expect("weekly");
    assert_eq!(weekly.status(), 200);
    let weekly_json: serde_json::Value = weekly.json().await.expect("weekly json");
    assert_eq!(weekly_json["stats"]["repo_count"], 1);
    assert!(weekly_json["markdown"]
        .as_str()
        .unwrap_or_default()
        .contains("| 排名 |"));

    // 界面一键退出服务：发送后服务优雅关闭
    let shutdown_resp = client
        .post(format!("{base}/api/shutdown"))
        .header("x-gh-scout", "1")
        .send()
        .await
        .expect("shutdown");
    assert_eq!(shutdown_resp.status(), 200);
    drop(shutdown);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    // 服务已停止，后续请求应当失败（连接被拒绝）
    assert!(client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .is_err());
}
