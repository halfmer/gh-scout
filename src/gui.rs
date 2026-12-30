use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    process::Command,
    sync::Arc,
};

use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, Notify},
};

use crate::{GhScoutService, SearchError, ServiceSearchInput, WeeklyRequest};

const INDEX_HTML: &str = include_str!("gui_assets/index.html");
const STYLE_CSS: &str = include_str!("gui_assets/style.css");
const APP_JS: &str = include_str!("gui_assets/app.js");

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;

/// 绑定回环地址 127.0.0.1:port（port 传 0 由系统分配空闲端口），绝不对外网开放。
pub async fn bind_loopback(port: u16) -> Result<TcpListener, SearchError> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .map_err(|error| {
            SearchError::InvalidInput(format!(
                "无法绑定本地界面端口 127.0.0.1:{port}：{error}。可换用 --gui-port 指定其它端口（如 0 自动分配）。"
            ))
        })?;
    Ok(listener)
}

/// 持续运行 GUI HTTP 服务，直到收到 Ctrl+C 或界面调用 /api/shutdown。
pub async fn serve(listener: TcpListener, service: Arc<GhScoutService>) -> Result<(), SearchError> {
    serve_inner(listener, service, None).await
}

/// 支持外部 shutdown 信号的版本，便于集成测试结束后干净关闭服务。
pub async fn serve_until(
    listener: TcpListener,
    service: Arc<GhScoutService>,
    shutdown: oneshot::Receiver<()>,
) -> Result<(), SearchError> {
    serve_inner(listener, service, Some(shutdown)).await
}

async fn serve_inner(
    listener: TcpListener,
    service: Arc<GhScoutService>,
    external_shutdown: Option<oneshot::Receiver<()>>,
) -> Result<(), SearchError> {
    let notify = Arc::new(Notify::new());
    let mut external_shutdown = external_shutdown;
    loop {
        tokio::select! {
            () = notify.notified() => {
                eprintln!("gh-scout GUI：收到界面退出请求，正在关闭本地服务...");
                return Ok(());
            }
            _ = async {
                if let Some(receiver) = &mut external_shutdown {
                    let _ = receiver.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                return Ok(());
            }
            accepted = listener.accept() => {
                let (stream, _peer) = accepted.map_err(|error| {
                    SearchError::Network(format!("接受本地界面连接失败：{error}"))
                })?;
                let service = service.clone();
                let notify = notify.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(stream, service, notify).await;
                });
            }
        }
    }
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn handle_connection(
    mut stream: TcpStream,
    service: Arc<GhScoutService>,
    notify: Arc<Notify>,
) -> Result<(), std::io::Error> {
    let request = match read_request(&mut stream).await {
        Ok(request) => request,
        Err((status, message)) => {
            let body = serde_json::to_vec(&json!({
                "error": { "code": "bad_request", "message": message }
            }))
            .unwrap_or_default();
            write_response(
                &mut stream,
                status,
                "application/json; charset=utf-8",
                &body,
            )
            .await?;
            return Ok(());
        }
    };

    // DNS rebinding 防护：只允许通过 127.0.0.1 / localhost 访问。
    if let Some(host) = request.headers.get("host") {
        let hostname = host.split(':').next().unwrap_or("").trim();
        if hostname != "127.0.0.1" && !hostname.eq_ignore_ascii_case("localhost") {
            let body = r#"{"error":{"code":"forbidden","message":"Host 头不合法，已拒绝可能的 DNS rebinding 访问"}}"#.as_bytes();
            write_response(&mut stream, 403, "application/json; charset=utf-8", body).await?;
            return Ok(());
        }
    }

    let is_write = request.method != "GET" && request.method != "HEAD";
    if is_write {
        // CSRF 防护：自定义头强制触发 CORS 预检，本服务不发送 CORS 允许头。
        let header_ok = request
            .headers
            .get("x-gh-scout")
            .map(|value| value == "1")
            .unwrap_or(false);
        let fetch_site_cross = request
            .headers
            .get("sec-fetch-site")
            .map(|value| value.eq_ignore_ascii_case("cross-site"))
            .unwrap_or(false);
        let origin_bad = request.headers.get("origin").is_some_and(|origin| {
            !(origin.starts_with("http://127.0.0.1:") || origin.starts_with("http://localhost:"))
        });
        if !header_ok || fetch_site_cross || origin_bad {
            let body = r#"{"error":{"code":"forbidden","message":"缺少 x-gh-scout: 1 请求头或来源不被允许（防跨站请求保护）"}}"#.as_bytes();
            write_response(&mut stream, 403, "application/json; charset=utf-8", body).await?;
            return Ok(());
        }
    }

    let (status, content_type, body) = route_request(&request, service.as_ref(), &notify).await;
    write_response(&mut stream, status, content_type, &body).await
}

async fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((431, "请求头过大".to_owned()));
        }
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| (400, format!("读取请求失败：{error}")))?;
        if read == 0 {
            return Err((400, "客户端在请求头发送完成前断开连接".to_owned()));
        }
        buf.extend_from_slice(&chunk[..read]);
    };

    let head = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| (400, "请求头不是合法 UTF-8".to_owned()))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_uppercase();
    let raw_path = parts.next().unwrap_or("");
    if method.is_empty() || raw_path.is_empty() {
        return Err((400, "非法请求行".to_owned()));
    }
    let path = raw_path.split('?').next().unwrap_or("/").to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err((413, "请求体超过 256 KB 上限".to_owned()));
    }

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| (400, format!("读取请求体失败：{error}")))?;
        if read == 0 {
            return Err((400, "请求体未完整发送即断开连接".to_owned()));
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);

    Ok(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

async fn route_request(
    request: &HttpRequest,
    service: &GhScoutService,
    notify: &Arc<Notify>,
) -> (u16, &'static str, Vec<u8>) {
    let json_type = "application/json; charset=utf-8";
    if request.method == "GET" || request.method == "HEAD" {
        return match request.path.as_str() {
            "/" | "/index.html" => (
                200,
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes().to_vec(),
            ),
            "/style.css" => (
                200,
                "text/css; charset=utf-8",
                STYLE_CSS.as_bytes().to_vec(),
            ),
            "/app.js" => (
                200,
                "application/javascript; charset=utf-8",
                APP_JS.as_bytes().to_vec(),
            ),
            "/favicon.ico" => (204, "image/x-icon", Vec::new()),
            "/api/board-catalog" => (
                200,
                json_type,
                include_bytes!("../board-references/catalog.json").to_vec(),
            ),
            "/api/status" => match serde_json::to_vec(&service.status()) {
                Ok(bytes) => (200, json_type, bytes),
                Err(error) => internal_json_error(&error.to_string()),
            },
            _ => not_found(),
        };
    }

    if request.method != "POST" {
        return (
            405,
            json_type,
            serde_json::to_vec(
                &json!({"error": {"code": "method_not_allowed", "message": "仅支持 GET / POST"}}),
            )
            .unwrap_or_default(),
        );
    }

    match request.path.as_str() {
        "/api/search" => match serde_json::from_slice::<ServiceSearchInput>(&request.body) {
            Ok(input) => match service.search(input).await {
                Ok(response) => to_json_bytes(200, &response),
                Err(error) => error_json(&error),
            },
            Err(error) => bad_json(format!("JSON 参数格式不正确：{error}")),
        },
        "/api/weekly" => match serde_json::from_slice::<WeeklyRequest>(&request.body) {
            Ok(weekly_request) => match service.weekly(weekly_request).await {
                Ok(report) => to_json_bytes(200, &report),
                Err(error) => error_json(&error),
            },
            Err(error) => bad_json(format!("JSON 参数格式不正确：{error}")),
        },
        "/api/config" => match serde_json::from_slice::<ConfigUpdate>(&request.body) {
            Ok(update) => {
                match service.update_guard(update.guard, update.strict_language_default) {
                    Ok(()) => to_json_bytes(200, &service.status()),
                    Err(error) => error_json(&error),
                }
            }
            Err(error) => bad_json(format!("配置 JSON 格式不正确：{error}")),
        },
        "/api/cache/clear" => {
            service.clear_cache();
            to_json_bytes(200, &json!({"ok": true, "status": service.status()}))
        }
        "/api/circuit/reset" => {
            service.reset_circuit();
            to_json_bytes(200, &json!({"ok": true, "status": service.status()}))
        }
        "/api/shutdown" => {
            let response = to_json_bytes(
                200,
                &json!({"ok": true, "message": "gh-scout 本地服务即将关闭"}),
            );
            let notify = notify.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                notify.notify_waiters();
            });
            response
        }
        _ => not_found(),
    }
}

#[derive(serde::Deserialize)]
struct ConfigUpdate {
    guard: crate::GuardConfig,
    strict_language_default: Option<bool>,
}

fn to_json_bytes<T: serde::Serialize>(status: u16, value: &T) -> (u16, &'static str, Vec<u8>) {
    match serde_json::to_vec(value) {
        Ok(bytes) => (status, "application/json; charset=utf-8", bytes),
        Err(error) => internal_json_error(&error.to_string()),
    }
}

fn bad_json(message: String) -> (u16, &'static str, Vec<u8>) {
    (
        400,
        "application/json; charset=utf-8",
        serde_json::to_vec(&json!({"error": {"code": "invalid_input", "message": message}}))
            .unwrap_or_default(),
    )
}

fn not_found() -> (u16, &'static str, Vec<u8>) {
    (
        404,
        "application/json; charset=utf-8",
        r#"{"error":{"code":"not_found","message":"路径不存在"}}"#
            .as_bytes()
            .to_vec(),
    )
}

fn internal_json_error(message: &str) -> (u16, &'static str, Vec<u8>) {
    (
        500,
        "application/json; charset=utf-8",
        serde_json::to_vec(&json!({"error": {"code": "internal", "message": message}}))
            .unwrap_or_default(),
    )
}

fn error_json(error: &SearchError) -> (u16, &'static str, Vec<u8>) {
    let status = match error {
        SearchError::InvalidInput(_) | SearchError::Config(_) => 400,
        SearchError::RateLimited { .. } => 429,
        SearchError::Authentication(_) => 401,
        SearchError::Network(_) => 502,
        SearchError::Api { status, .. } => {
            if (400..=599).contains(status) {
                *status
            } else {
                502
            }
        }
        SearchError::Provider(_) => 502,
        SearchError::Serialization(_) => 500,
    };
    let mut value =
        serde_json::to_value(crate::ErrorResponse::from_error(error)).unwrap_or_default();
    if let Some(obj) = value.get_mut("error").and_then(|e| e.as_object_mut()) {
        obj.insert("exit_code".to_owned(), serde_json::json!(error.exit_code()));
    }
    (
        status,
        "application/json; charset=utf-8",
        serde_json::to_vec(&value).unwrap_or_default(),
    )
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), std::io::Error> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let cache_control = if content_type.starts_with("text/html")
        || content_type.starts_with("text/css")
        || content_type.starts_with("application/javascript")
    {
        "public, max-age=3600"
    } else {
        "no-store"
    };
    let csp = "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: {cache_control}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nContent-Security-Policy: {csp}\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

/// 使用系统默认浏览器打开本地界面地址（失败时不影响服务本身运行，打印提示即可）。
pub fn open_in_browser(url: &str) {
    let result = if cfg!(target_os = "windows") {
        Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(url).spawn()
    } else {
        Command::new("xdg-open").arg(url).spawn()
    };
    if let Err(error) = result {
        eprintln!("提示：无法自动打开浏览器（{error}），请手动在浏览器访问：{url}");
    }
}
