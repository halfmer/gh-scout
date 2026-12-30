use std::{env, time::Duration};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::{
    header::{HeaderMap, ACCEPT, RETRY_AFTER},
    Client, Response, StatusCode,
};
use serde::{Deserialize, Serialize};

use crate::{BoardFiles, Repository, SearchConfig, SearchError, SearchPage};

const GITHUB_API_BASE: &str = "https://api.github.com";
const API_VERSION: &str = "2022-11-28";

/// 可替换的 GitHub 访问接口，测试可注入 mock provider。
#[async_trait]
pub trait GitHubProvider: Send + Sync {
    async fn search_repositories(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
    ) -> Result<SearchPage, SearchError>;

    /// 支持服务端排序（如 stars、forks、updated）的扩展接口。
    /// 默认回退到普通搜索，保证自定义 mock 实现无需改动即可编译。
    async fn search_repositories_with_sort(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
        sort: Option<&str>,
    ) -> Result<SearchPage, SearchError> {
        let _ = sort;
        self.search_repositories(query, page, per_page).await
    }

    /// 读取仓库 README 正文摘录（走 GitHub Core REST 配额，不占 Search API 配额）。
    /// 默认返回 Ok(None)，便于现有 mock provider 无改动编译；404（无 README）也返回 Ok(None)。
    async fn fetch_readme_text(&self, full_name: &str) -> Result<Option<String>, SearchError> {
        let _ = full_name;
        Ok(None)
    }

    /// 默认不提供文件树。None 表示无法核对，不等于仓库没有设计文件。
    async fn fetch_board_files(&self, _full_name: &str) -> Result<Option<BoardFiles>, SearchError> {
        Ok(None)
    }
}

#[derive(Deserialize)]
struct GitTree {
    truncated: bool,
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    mode: String,
    size: Option<u64>,
}

/// GitHub 官方 REST API v3 客户端。
pub struct GitHubClient {
    client: Client,
    base_url: String,
    token: Option<String>,
    max_retries: usize,
}

impl GitHubClient {
    pub fn from_env(config: &SearchConfig) -> Result<Self, SearchError> {
        let token = env::var("GITHUB_TOKEN")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Self::with_options(
            token,
            GITHUB_API_BASE,
            Duration::from_secs(config.timeout_seconds),
            config.max_retries,
        )
    }

    /// 允许测试指向 mock HTTP 服务，也允许未来兼容 GitHub Enterprise。
    pub fn with_options(
        token: Option<String>,
        base_url: impl Into<String>,
        timeout: Duration,
        max_retries: usize,
    ) -> Result<Self, SearchError> {
        if let Some(token) = &token {
            if token.chars().any(char::is_control) {
                return Err(SearchError::Config(
                    "GITHUB_TOKEN 含有非法控制字符".to_owned(),
                ));
            }
        }
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        let parsed = reqwest::Url::parse(&base_url)
            .map_err(|_| SearchError::Config("GitHub API base_url 不是合法 URL".to_owned()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(SearchError::Config(
                "GitHub API base_url 只支持 http 或 https".to_owned(),
            ));
        }
        let client = Client::builder()
            .timeout(timeout)
            .user_agent(concat!("gh-scout/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| {
                SearchError::Config(format!("无法创建 GitHub HTTP 客户端：{error}"))
            })?;
        Ok(Self {
            client,
            base_url,
            token: token.filter(|value| !value.is_empty()),
            max_retries,
        })
    }

    async fn request_page(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
        sort: Option<&str>,
    ) -> Result<SearchPage, SearchError> {
        let url = format!("{}/search/repositories", self.base_url);
        let params = SearchParams {
            q: query,
            page,
            per_page,
            sort,
        };
        let mut attempt = 0;
        loop {
            let mut request = self
                .client
                .get(&url)
                .header(ACCEPT, "application/vnd.github+json")
                .header("X-GitHub-Api-Version", API_VERSION)
                .query(&params);
            if let Some(token) = &self.token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    return response
                        .json::<RawSearchPage>()
                        .await
                        .map(SearchPage::from)
                        .map_err(|_| SearchError::Api {
                            status: StatusCode::OK.as_u16(),
                            message: "GitHub 返回了无法解析的仓库数据".to_owned(),
                        });
                }
                Ok(response) => {
                    let status = response.status();
                    let retryable = matches!(
                        status,
                        StatusCode::REQUEST_TIMEOUT
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::INTERNAL_SERVER_ERROR
                            | StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    );
                    let rate_limited = is_rate_limited(&response).await;
                    if retryable && !rate_limited && attempt < self.max_retries {
                        sleep_before_retry(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(classify_error(response, rate_limited).await);
                }
                Err(error) => {
                    if attempt < self.max_retries
                        && (error.is_timeout()
                            || error.is_connect()
                            || error.is_request()
                            || error.is_body())
                    {
                        sleep_before_retry(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    let reason = if error.is_timeout() {
                        "请求超时，请检查网络或增大 search.timeout_seconds"
                    } else if error.is_connect() {
                        "无法连接 GitHub，请检查网络、代理和 DNS 设置"
                    } else {
                        "GitHub 请求失败，请稍后重试"
                    };
                    return Err(SearchError::Network(reason.to_owned()));
                }
            }
        }
    }

    /// 拉取单仓库 README 原始文本（最多读取前 64 KB 字节并截取 8000 字符用于关键词匹配）。
    async fn request_readme(&self, full_name: &str) -> Result<Option<String>, SearchError> {
        validate_repo_full_name(full_name)?;
        let url = format!("{}/repos/{full_name}/readme", self.base_url);
        let mut attempt = 0;
        loop {
            let mut request = self
                .client
                .get(&url)
                .header(ACCEPT, "application/vnd.github.raw+json")
                .header("X-GitHub-Api-Version", API_VERSION);
            if let Some(token) = &self.token {
                request = request.bearer_auth(token);
            }
            match request.send().await {
                Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                    return Ok(None);
                }
                Ok(response) if response.status().is_success() => {
                    let bytes = response.bytes().await.map_err(|error| {
                        if error.is_timeout() {
                            SearchError::Network("读取 README 响应超时".to_owned())
                        } else {
                            SearchError::Network("读取 README 响应体失败".to_owned())
                        }
                    })?;
                    let slice = &bytes[..bytes.len().min(65_536)];
                    let text: String = String::from_utf8_lossy(slice)
                        .trim()
                        .chars()
                        .take(8_000)
                        .collect();
                    return Ok(if text.is_empty() { None } else { Some(text) });
                }
                Ok(response) => {
                    let status = response.status();
                    let retryable = matches!(
                        status,
                        StatusCode::REQUEST_TIMEOUT
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::INTERNAL_SERVER_ERROR
                            | StatusCode::BAD_GATEWAY
                            | StatusCode::SERVICE_UNAVAILABLE
                            | StatusCode::GATEWAY_TIMEOUT
                    );
                    let rate_limited = is_rate_limited(&response).await;
                    if retryable && !rate_limited && attempt < self.max_retries {
                        sleep_before_retry(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(classify_error(response, rate_limited).await);
                }
                Err(error) => {
                    if attempt < self.max_retries
                        && (error.is_timeout()
                            || error.is_connect()
                            || error.is_request()
                            || error.is_body())
                    {
                        sleep_before_retry(attempt).await;
                        attempt += 1;
                        continue;
                    }
                    let reason = if error.is_timeout() {
                        "README 请求超时，请检查网络"
                    } else if error.is_connect() {
                        "README 请求无法连接 GitHub"
                    } else {
                        "README 网络请求失败"
                    };
                    return Err(SearchError::Network(reason.to_owned()));
                }
            }
        }
    }
}

fn validate_repo_full_name(full_name: &str) -> Result<(), SearchError> {
    let parts: Vec<&str> = full_name.split('/').collect();
    let valid_segment = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars().count() <= 100
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    };
    if parts.len() != 2 || !valid_segment(parts[0]) || !valid_segment(parts[1]) {
        return Err(SearchError::InvalidInput(format!(
            "非法的仓库全名：{full_name}（应为 owner/repo 格式）"
        )));
    }
    Ok(())
}

#[async_trait]
impl GitHubProvider for GitHubClient {
    async fn search_repositories(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        self.search_repositories_with_sort(query, page, per_page, None)
            .await
    }

    async fn search_repositories_with_sort(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
        sort: Option<&str>,
    ) -> Result<SearchPage, SearchError> {
        if query.trim().is_empty() {
            return Err(SearchError::InvalidInput(
                "GitHub 查询语句不能为空".to_owned(),
            ));
        }
        if page == 0 || !(1..=100).contains(&per_page) {
            return Err(SearchError::InvalidInput(
                "分页参数必须满足 page >= 1 且 1 <= per_page <= 100".to_owned(),
            ));
        }
        if let Some(sort) = sort {
            if !matches!(sort, "stars" | "forks" | "updated") {
                return Err(SearchError::InvalidInput(format!(
                    "不支持的排序方式：{sort}（可选 stars、forks、updated）"
                )));
            }
        }
        self.request_page(query, page, per_page, sort).await
    }

    async fn fetch_readme_text(&self, full_name: &str) -> Result<Option<String>, SearchError> {
        self.request_readme(full_name).await
    }

    async fn fetch_board_files(&self, full_name: &str) -> Result<Option<BoardFiles>, SearchError> {
        validate_repo_full_name(full_name)?;
        let mut request = self
            .client
            .get(format!(
                "{}/repos/{full_name}/git/trees/HEAD?recursive=1",
                self.base_url
            ))
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let network_error = |_| SearchError::Network("读取 GitHub 仓库目录失败".to_owned());
        let mut response = request.send().await.map_err(network_error)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            let limited = is_rate_limited(&response).await;
            return Err(classify_error(response, limited).await);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err(SearchError::Provider("仓库目录超过 8 MiB，无法核对".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        let tree: GitTree = serde_json::from_slice(&bytes)
            .map_err(|_| SearchError::Provider("无法解析 GitHub 仓库目录".into()))?;
        let paths = tree
            .tree
            .iter()
            .filter(|e| {
                matches!(e.mode.as_str(), "100644" | "100755") && e.size.is_some_and(|n| n > 0)
            })
            .map(|e| e.path.as_str());
        Ok(Some(BoardFiles::from_paths(
            full_name,
            paths,
            tree.truncated,
        )))
    }
}

async fn is_rate_limited(response: &Response) -> bool {
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        return true;
    }
    if response.status() != StatusCode::FORBIDDEN {
        return false;
    }
    if header_value(response.headers(), "x-ratelimit-remaining") == Some("0") {
        return true;
    }
    // 避免为判定错误类型读取两遍 body；secondary rate limit 由 classify_error 再识别。
    false
}

async fn classify_error(response: Response, mut rate_limited: bool) -> SearchError {
    let status = response.status();
    let reset_at = parse_reset(response.headers());
    let retry_after = header_value(response.headers(), RETRY_AFTER.as_str()).map(str::to_owned);
    let message = response
        .text()
        .await
        .ok()
        .and_then(|body| {
            serde_json::from_str::<ApiMessage>(&body)
                .ok()
                .map(|message| message.message)
        })
        .unwrap_or_else(|| "未返回错误详情".to_owned());
    if status == StatusCode::FORBIDDEN && message.to_ascii_lowercase().contains("rate limit") {
        rate_limited = true;
    }
    if status == StatusCode::UNAUTHORIZED {
        return SearchError::Authentication(
            "Token 无效或已过期，请检查 GITHUB_TOKEN；匿名访问可取消该环境变量".to_owned(),
        );
    }
    if rate_limited {
        let retry_hint = match (&reset_at, retry_after) {
            (Some(reset), _) => format!("重置时间：{reset}"),
            (None, Some(seconds)) => format!("建议等待 {seconds} 秒"),
            _ => "请稍后重试".to_owned(),
        };
        return SearchError::RateLimited {
            message: format!(
                "{message}。{retry_hint}；可配置有效 GITHUB_TOKEN、减少扩展查询数或降低 --limit"
            ),
            reset_at,
        };
    }
    SearchError::Api {
        status: status.as_u16(),
        message,
    }
}

fn parse_reset(headers: &HeaderMap) -> Option<String> {
    let timestamp = header_value(headers, "x-ratelimit-reset")?
        .parse::<i64>()
        .ok()?;
    DateTime::from_timestamp(timestamp, 0).map(|value| value.to_rfc3339())
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

async fn sleep_before_retry(attempt: usize) {
    let exponent = attempt.min(4) as u32;
    let delay = Duration::from_millis(200u64.saturating_mul(2u64.saturating_pow(exponent)));
    tokio::time::sleep(delay).await;
}

#[derive(Debug, Serialize)]
struct SearchParams<'a> {
    q: &'a str,
    page: u32,
    per_page: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    sort: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct ApiMessage {
    message: String,
}

#[derive(Debug, Deserialize)]
struct RawSearchPage {
    total_count: u64,
    #[serde(default)]
    incomplete_results: bool,
    items: Vec<RawRepository>,
}

impl From<RawSearchPage> for SearchPage {
    fn from(page: RawSearchPage) -> Self {
        Self {
            total_count: page.total_count,
            incomplete_results: page.incomplete_results,
            items: page.items.into_iter().map(Repository::from).collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawRepository {
    id: u64,
    full_name: String,
    html_url: String,
    description: Option<String>,
    #[serde(default)]
    stargazers_count: u64,
    #[serde(default)]
    forks_count: u64,
    language: Option<String>,
    updated_at: DateTime<Utc>,
    pushed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    fork: bool,
    license: Option<RawLicense>,
    #[serde(default)]
    topics: Vec<String>,
}

impl From<RawRepository> for Repository {
    fn from(repository: RawRepository) -> Self {
        Self {
            id: repository.id,
            full_name: repository.full_name,
            html_url: repository.html_url,
            description: repository.description,
            stars: repository.stargazers_count,
            forks: repository.forks_count,
            language: repository.language,
            updated_at: repository.updated_at,
            pushed_at: repository.pushed_at,
            archived: repository.archived,
            fork: repository.fork,
            license: repository.license.map(|license| license.spdx_id),
            topics: repository.topics,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawLicense {
    spdx_id: String,
}
