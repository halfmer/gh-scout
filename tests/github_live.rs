use gh_scout::{GitHubClient, GitHubProvider, SearchConfig};

/// 可选真实集成测试：GH_SCOUT_LIVE_TEST=1 cargo test --test github_live -- --ignored
#[tokio::test]
#[ignore = "需要显式设置 GH_SCOUT_LIVE_TEST=1，并会访问真实 GitHub API"]
async fn searches_real_github_when_explicitly_enabled() {
    if std::env::var("GH_SCOUT_LIVE_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let client = GitHubClient::from_env(&SearchConfig::default()).expect("GitHub client");
    let page = client
        .search_repositories("serial language:Rust archived:false fork:false", 1, 1)
        .await
        .expect("real GitHub search");
    assert!(page.items.len() <= 1);
    if page.total_count > 0 {
        assert!(!page.items[0].full_name.is_empty());
    }
}
