//! 防限流与跨进程缓存装饰器：包装任意 [`GitHubProvider`]，对搜索请求统一做
//! 内存缓存 + 可选跨进程磁盘缓存、请求间隔节流、限流熔断冷却与请求计数。
//! 所有 CLI / GUI / MCP 调用最终都经过这一层，保证多处入口不会把 GitHub Search 打爆。

use std::collections::HashMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::config::GuardConfig;
use crate::error::SearchError;
use crate::github::GitHubProvider;
use crate::model::SearchPage;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GovernorStats {
    /// 真实发往上游 GitHub 的 HTTP 请求次数（不含缓存命中与本地拦截）。
    pub http_requests: u64,
    /// 内存或磁盘缓存命中次数（这些调用没有向 GitHub 发请求）。
    pub cache_hits: u64,
    /// 触发 403/429/配额耗尽后进入熔断冷却的次数。
    pub circuit_breaks: u64,
    /// 当前是否正处于熔断冷却期（冷却中拒绝向上游发搜索请求）。
    pub circuit_open: bool,
    /// 距熔断冷却结束还剩多少秒。
    pub cooldown_remaining_seconds: u64,
    pub guard: GuardConfig,
    /// 本次进程内跨实例/跨进程磁盘缓存命中次数。
    #[serde(default)]
    pub disk_cache_hits: u64,
    /// 当前磁盘缓存文件数量。
    #[serde(default)]
    pub disk_cache_entries: usize,
    /// 当前磁盘缓存实际占用字节数。
    #[serde(default)]
    pub disk_cache_bytes: u64,
    /// 当前生效的磁盘缓存目录（未启用或未开启持久化能力时为 None）。
    #[serde(default)]
    pub disk_cache_dir: Option<String>,
}

#[derive(Debug)]
struct GovernorState {
    cache: HashMap<String, (Instant, SearchPage)>,
    next_allowed_at: Option<Instant>,
    blocked_until: Option<Instant>,
    http_requests: u64,
    cache_hits: u64,
    circuit_breaks: u64,
    disk_cache_hits: u64,
    last_sweep: Option<Instant>,
}

type CoreCache<T> = Mutex<HashMap<String, (Instant, Option<T>)>>;

pub struct GovernedProvider {
    inner: Arc<dyn GitHubProvider>,
    settings: Arc<Mutex<GuardConfig>>,
    state: Arc<Mutex<GovernorState>>,
    /// README 小容量内存缓存（仅进程内），TTL 复用 cache_ttl_seconds。
    readme_cache: CoreCache<String>,
    board_cache: CoreCache<crate::BoardFiles>,
    /// 是否具备使用磁盘持久化的能力（`new` 默认 false，仅 `with_persistent_cache` 为 true，
    /// 避免测试注入 mock 后误写用户真实缓存目录）。
    supports_disk: bool,
    /// 持久化缓存与快照的根目录（如 %LOCALAPPDATA%\gh-scout 或用户配置的 D 盘目录）。
    disk_root: RwLock<Option<PathBuf>>,
    setup_warning: Mutex<Option<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskCacheEntry {
    key: String,
    stored_at_unix: i64,
    page: SearchPage,
}

/// 跨进程共享的限流熔断冷却记录（不含 Token、查询文本或任何密钥，单文件仅数十字节）。
#[derive(Debug, Serialize, Deserialize)]
struct CircuitCooldownFile {
    blocked_until_unix: i64,
}

/// 默认缓存根目录：Windows 为 `%LOCALAPPDATA%\gh-scout`，macOS/Linux 为 XDG 缓存目录。
pub fn default_cache_root() -> PathBuf {
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local).join("gh-scout");
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("gh-scout");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".cache").join("gh-scout");
        }
    }
    std::env::temp_dir().join("gh-scout-cache")
}

fn resolve_root(custom: &Option<String>) -> PathBuf {
    if let Some(value) = custom {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    default_cache_root()
}

fn cache_key(query: &str, page: u32, per_page: u32, sort: &str) -> String {
    format!("{query}\u{1f}{page}\u{1f}{per_page}\u{1f}{sort}")
}

fn disk_entry_path(dir: &Path, key: &str) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    dir.join(format!("{:016x}.json", hasher.finish()))
}

fn read_disk_entry(dir: &Path, key: &str, ttl_seconds: u64) -> Option<SearchPage> {
    if ttl_seconds == 0 {
        return None;
    }
    let raw = fs::read_to_string(disk_entry_path(dir, key)).ok()?;
    let entry: DiskCacheEntry = serde_json::from_str(&raw).ok()?;
    // 文件内保存完整 key，杜绝哈希碰撞或串文件返回错误查询结果。
    if entry.key != key {
        return None;
    }
    let age = Utc::now().timestamp() - entry.stored_at_unix;
    if age >= 0 && age < ttl_seconds as i64 {
        Some(entry.page)
    } else {
        None
    }
}

fn write_disk_entry(dir: &Path, key: &str, page: &SearchPage) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let entry = DiskCacheEntry {
        key: key.to_owned(),
        stored_at_unix: Utc::now().timestamp(),
        page: page.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&entry) {
        // 即使并发写导致半截文件，读取方也会因 JSON 解析失败或 key 不一致按未命中处理，不会返回脏数据。
        let _ = fs::write(disk_entry_path(dir, key), bytes);
    }
}

fn is_entry_fresh(stored_at_unix: i64, ttl_seconds: u64, now_unix: i64) -> bool {
    let age = now_unix - stored_at_unix;
    age >= -300 && age < ttl_seconds as i64
}

fn sweep_disk_cache(dir: &Path, ttl_seconds: u64, max_entries: usize) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let now_unix = Utc::now().timestamp();
    let mut alive: Vec<(PathBuf, i64)> = Vec::new();
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        match entry.metadata() {
            Ok(m) if m.is_file() => {}
            _ => continue,
        }
        let parsed = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<DiskCacheEntry>(&raw).ok());
        match parsed {
            Some(item)
                if ttl_seconds > 0
                    && is_entry_fresh(item.stored_at_unix, ttl_seconds, now_unix) =>
            {
                alive.push((path, item.stored_at_unix));
            }
            _ => {
                let _ = fs::remove_file(&path);
            }
        }
    }
    if alive.len() > max_entries {
        alive.sort_by_key(|(_, ts)| *ts);
        let excess = alive.len() - max_entries;
        for (path, _) in alive.into_iter().take(excess) {
            let _ = fs::remove_file(path);
        }
    }
}

fn disk_cache_metrics(dir: &Path) -> (usize, u64) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                count += 1;
                bytes += meta.len();
            }
        }
    }
    (count, bytes)
}

impl GovernedProvider {
    /// 仅启用进程内缓存与熔断（测试注入 mock 或外部自定义 Provider 时使用，不写磁盘）。
    pub fn new(inner: Arc<dyn GitHubProvider>, settings: GuardConfig) -> Self {
        Self {
            inner,
            settings: Arc::new(Mutex::new(settings)),
            state: Arc::new(Mutex::new(GovernorState {
                cache: HashMap::new(),
                next_allowed_at: None,
                blocked_until: None,
                http_requests: 0,
                cache_hits: 0,
                circuit_breaks: 0,
                disk_cache_hits: 0,
                last_sweep: None,
            })),
            readme_cache: CoreCache::default(),
            board_cache: CoreCache::default(),
            supports_disk: false,
            disk_root: RwLock::new(None),
            setup_warning: Mutex::new(None),
        }
    }

    /// 启用跨进程磁盘缓存（供 CLI / GUI / MCP 的 `GhScoutService::from_config` 使用）。
    /// 若默认目录创建失败会降级为内存缓存并在首次搜索时附带 warning，绝不静默丢错误或阻断搜索。
    pub fn with_persistent_cache(
        inner: Arc<dyn GitHubProvider>,
        settings: GuardConfig,
        custom_root: Option<PathBuf>,
    ) -> Self {
        let mut provider = Self {
            inner,
            settings: Arc::new(Mutex::new(settings)),
            state: Arc::new(Mutex::new(GovernorState {
                cache: HashMap::new(),
                next_allowed_at: None,
                blocked_until: None,
                http_requests: 0,
                cache_hits: 0,
                circuit_breaks: 0,
                disk_cache_hits: 0,
                last_sweep: None,
            })),
            readme_cache: CoreCache::default(),
            board_cache: CoreCache::default(),
            supports_disk: true,
            disk_root: RwLock::new(None),
            setup_warning: Mutex::new(None),
        };
        let root = custom_root.unwrap_or_else(|| {
            let configured = provider
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .disk_cache_dir
                .clone();
            resolve_root(&configured)
        });
        match prepare_root(&root) {
            Ok(()) => {
                *provider
                    .disk_root
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner()) = Some(root);
            }
            Err(message) => {
                *provider
                    .setup_warning
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(message);
            }
        }
        provider
    }

    /// 取出一次性初始化警告（若持久化缓存目录不可用，提醒已自动降级为内存缓存）。
    pub fn take_setup_warning(&self) -> Option<String> {
        self.setup_warning
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub fn inner(&self) -> &Arc<dyn GitHubProvider> {
        &self.inner
    }

    pub fn settings(&self) -> GuardConfig {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn update_settings(&self, new_settings: GuardConfig) -> Result<(), SearchError> {
        new_settings.validate()?;
        if self.supports_disk {
            let new_root = resolve_root(&new_settings.disk_cache_dir);
            let need_create = new_settings.disk_cache_enabled
                && self.active_disk_root() != Some(new_root.clone());
            if need_create {
                prepare_root(&new_root).map_err(SearchError::Config)?;
            }
            let mut root_guard = self.disk_root.write().unwrap_or_else(|e| e.into_inner());
            *root_guard = Some(new_root);
        }
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = new_settings;
        Ok(())
    }

    fn active_disk_root(&self) -> Option<PathBuf> {
        self.disk_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn active_disk_dir(&self) -> Option<PathBuf> {
        if !self.supports_disk {
            return None;
        }
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        if !settings.disk_cache_enabled || settings.cache_ttl_seconds == 0 {
            return None;
        }
        self.active_disk_root()
            .map(|root| root.join("search-cache"))
    }

    /// 跨进程熔断冷却文件路径（位于缓存根目录，与 search-cache 同级）。
    /// 只要开启 `disk_cache_enabled` 就生效（即使用户把结果缓存 TTL 设为 0 也仍保护配额）。
    fn circuit_file_path(&self) -> Option<PathBuf> {
        if !self.supports_disk {
            return None;
        }
        let enabled = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disk_cache_enabled;
        if !enabled {
            return None;
        }
        self.active_disk_root()
            .map(|root| root.join("circuit-cooldown.json"))
    }

    fn persist_circuit_cooldown(&self, cooldown_secs: u64) {
        if let Some(path) = self.circuit_file_path() {
            let record = CircuitCooldownFile {
                blocked_until_unix: Utc::now().timestamp() + cooldown_secs as i64,
            };
            if let Ok(bytes) = serde_json::to_vec(&record) {
                let _ = fs::write(path, bytes);
            }
        }
    }

    /// 读取其他进程写入的熔断截止时间并合并进本进程内存状态。
    /// 安全约束：超过 1 小时的异常时间戳视为脏数据忽略；已过期的冷却文件顺手清理。
    fn sync_external_cooldown(&self) {
        let Some(path) = self.circuit_file_path() else {
            return;
        };
        let Ok(meta) = fs::metadata(&path) else {
            return;
        };
        if meta.len() > 4096 {
            let _ = fs::remove_file(&path);
            return;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(record) = serde_json::from_str::<CircuitCooldownFile>(&raw) else {
            return;
        };
        let now_unix = Utc::now().timestamp();
        let remain = record.blocked_until_unix - now_unix;
        if remain <= 0 {
            let _ = fs::remove_file(&path);
            return;
        }
        if remain > 3600 {
            return;
        }
        let external_until = Instant::now() + Duration::from_secs(remain as u64);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.blocked_until {
            Some(current) if current >= external_until => {}
            _ => state.blocked_until = Some(external_until),
        }
    }

    /// 清空内存搜索缓存、README 缓存以及本工具 `search-cache` 目录下的全部 `.json` 缓存文件。
    /// 不会删除用户放在该目录下的其他非 .json 文件，也不会清除 Star 快照与熔断状态。
    pub fn clear_cache(&self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache
            .clear();
        self.readme_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.board_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let dir = self
            .active_disk_root()
            .map(|root| root.join("search-cache"));
        if let Some(dir) = dir {
            if let Ok(read_dir) = fs::read_dir(dir) {
                for entry in read_dir.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|s| s.to_str()) == Some("json") {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }
    }

    /// 手动解除熔断冷却（供 GUI“我已处理限流”确认后使用）。
    pub fn reset_circuit(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.blocked_until = None;
            state.next_allowed_at = None;
        }
        if let Some(path) = self.circuit_file_path() {
            let _ = fs::remove_file(path);
        }
    }

    pub fn stats(&self) -> GovernorStats {
        self.sync_external_cooldown();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let cooldown_remaining_seconds = state
            .blocked_until
            .map(|until| {
                if until > now {
                    (until - now).as_secs().max(1)
                } else {
                    state.blocked_until = None;
                    0
                }
            })
            .unwrap_or(0);
        let circuit_open = cooldown_remaining_seconds > 0;
        let guard = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let disk_dir = self.active_disk_dir();
        let (disk_entries, disk_bytes, dir_string) = match &disk_dir {
            Some(dir) => {
                let (count, bytes) = disk_cache_metrics(dir);
                (count, bytes, Some(dir.to_string_lossy().into_owned()))
            }
            None => (0, 0, None),
        };
        GovernorStats {
            http_requests: state.http_requests,
            cache_hits: state.cache_hits,
            circuit_breaks: state.circuit_breaks,
            circuit_open,
            cooldown_remaining_seconds,
            guard,
            disk_cache_hits: state.disk_cache_hits,
            disk_cache_entries: disk_entries,
            disk_cache_bytes: disk_bytes,
            disk_cache_dir: dir_string,
        }
    }

    fn cache_ttl(&self) -> Duration {
        let secs = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cache_ttl_seconds;
        Duration::from_secs(secs)
    }

    fn note_rate_limited(&self) {
        let cooldown = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rate_limit_cooldown_seconds;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.circuit_breaks += 1;
            state.blocked_until = Some(Instant::now() + Duration::from_secs(cooldown));
        }
        self.persist_circuit_cooldown(cooldown);
    }

    /// 节流与熔断检查：普通间隔节流会睡眠等待错开请求（不当作限流中断查询）；
    /// 只有真正处于限流熔断冷却期时才返回 `SearchError::RateLimited`。
    async fn check_and_throttle(&self) -> Result<(), SearchError> {
        self.sync_external_cooldown();
        let interval_ms = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .min_interval_ms;
        let wait = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if let Some(until) = state.blocked_until {
                if until > now {
                    let remaining = (until - now).as_secs().max(1);
                    return Err(SearchError::RateLimited {
                        message: format!(
                            "本地防限流熔断保护生效中：此前刚触发 GitHub 限流，为避免加重封禁，已拦截本次请求（距冷却结束约 {remaining} 秒）。请等待冷却，或在 GUI 参数页调大缓存/降低查询组数。"
                        ),
                        reset_at: Some(
                            (Utc::now() + chrono::Duration::seconds(remaining as i64)).to_rfc3339(),
                        ),
                    });
                }
                state.blocked_until = None;
            }
            let wait = if interval_ms > 0 {
                let start_at = match state.next_allowed_at {
                    Some(next) if next > now => next,
                    _ => now,
                };
                state.next_allowed_at = Some(start_at + Duration::from_millis(interval_ms));
                start_at.saturating_duration_since(now)
            } else {
                Duration::ZERO
            };
            state.http_requests += 1;
            wait
        }; // 注意：离开作用域先释放 std Mutex，再进行 async sleep，绝不跨 await 持锁。

        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }

        // 睡眠等待期间其它并发查询可能已触发真实限流，醒来后复查熔断器避免雪上加霜。
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = state.blocked_until {
            if until > Instant::now() {
                let remaining = (until - Instant::now()).as_secs().max(1);
                return Err(SearchError::RateLimited {
                    message: format!(
                        "排队等待期间其它请求触发了 GitHub 限流，当前仍处于熔断冷却期（约剩 {remaining} 秒），已拦截本次外发请求。"
                    ),
                    reset_at: Some(
                        (Utc::now() + chrono::Duration::seconds(remaining as i64)).to_rfc3339(),
                    ),
                });
            }
        }
        Ok(())
    }

    async fn guarded_search(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
        sort: Option<&str>,
    ) -> Result<SearchPage, SearchError> {
        let key = cache_key(
            query,
            page,
            u32::from(per_page),
            sort.unwrap_or("bestmatch"),
        );
        let ttl = self.cache_ttl();
        // 1. 内存缓存。
        if !ttl.is_zero() {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((stored_at, cached)) = state.cache.get(&key).cloned() {
                if stored_at.elapsed() < ttl {
                    state.cache_hits += 1;
                    return Ok(cached);
                }
            }
        }

        // 2. 磁盘缓存（支持跨进程命中，且允许在熔断冷却期间提供新鲜缓存而不发外网请求）。
        if let Some(dir) = self.active_disk_dir() {
            let ttl_secs = ttl.as_secs();
            if let Some(page_data) = read_disk_entry(&dir, &key, ttl_secs) {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.cache_hits += 1;
                state.disk_cache_hits += 1;
                if state.cache.len() > 1024 {
                    state
                        .cache
                        .retain(|_, (t, _)| t.elapsed() < Duration::from_secs(ttl_secs));
                }
                state
                    .cache
                    .insert(key.clone(), (Instant::now(), page_data.clone()));
                return Ok(page_data);
            }
        }

        // 3. 熔断与节流检查后才真实请求上游。
        self.check_and_throttle().await?;

        let result = self
            .inner
            .search_repositories_with_sort(query, page, per_page, sort)
            .await;
        match result {
            Ok(page_data) => {
                if !ttl.is_zero() {
                    {
                        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if state.cache.len() > 1024 {
                            state.cache.retain(|_, (t, _)| t.elapsed() < ttl);
                        }
                        state
                            .cache
                            .insert(key.clone(), (Instant::now(), page_data.clone()));
                    }
                    if let Some(dir) = self.active_disk_dir() {
                        write_disk_entry(&dir, &key, &page_data);
                        let need_sweep = {
                            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            state
                                .last_sweep
                                .map(|t| t.elapsed().as_secs() >= 60)
                                .unwrap_or(true)
                        };
                        if need_sweep {
                            let (max_entries, ttl_secs) = {
                                let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
                                (s.disk_cache_max_entries, s.cache_ttl_seconds)
                            };
                            sweep_disk_cache(&dir, ttl_secs, max_entries);
                            self.state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .last_sweep = Some(Instant::now());
                        }
                    }
                }
                Ok(page_data)
            }
            Err(err @ SearchError::RateLimited { .. }) => {
                self.note_rate_limited();
                Err(err)
            }
            Err(err) => Err(err),
        }
    }
}

fn prepare_root(root: &Path) -> Result<(), String> {
    let search_dir = root.join("search-cache");
    fs::create_dir_all(&search_dir).map_err(|e| {
        format!(
            "无法创建磁盘缓存目录 {}（原因：{e}）。已自动降级为仅内存缓存，不影响正常搜索；可在参数页通过 disk_cache_dir 指定其他盘符（如 D:\\gh-scout-cache）。",
            search_dir.display()
        )
    })
}

#[async_trait]
impl GitHubProvider for GovernedProvider {
    async fn search_repositories(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
    ) -> Result<SearchPage, SearchError> {
        self.guarded_search(query, page, per_page, None).await
    }

    async fn search_repositories_with_sort(
        &self,
        query: &str,
        page: u32,
        per_page: u8,
        sort: Option<&str>,
    ) -> Result<SearchPage, SearchError> {
        self.guarded_search(query, page, per_page, sort).await
    }

    async fn fetch_readme_text(&self, full_name: &str) -> Result<Option<String>, SearchError> {
        self.guarded_core(
            full_name,
            &self.readme_cache,
            self.inner.fetch_readme_text(full_name),
        )
        .await
    }

    async fn fetch_board_files(
        &self,
        full_name: &str,
    ) -> Result<Option<crate::BoardFiles>, SearchError> {
        self.guarded_core(
            full_name,
            &self.board_cache,
            self.inner.fetch_board_files(full_name),
        )
        .await
    }
}

impl GovernedProvider {
    async fn guarded_core<T: Clone>(
        &self,
        full_name: &str,
        cache: &CoreCache<T>,
        fetch: impl std::future::Future<Output = Result<Option<T>, SearchError>>,
    ) -> Result<Option<T>, SearchError> {
        let ttl = self.cache_ttl();
        if !ttl.is_zero() {
            let cache = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((stored_at, value)) = cache.get(full_name) {
                if stored_at.elapsed() < ttl {
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .cache_hits += 1;
                    return Ok(value.clone());
                }
            }
        }
        self.check_and_throttle().await?;
        let result = fetch.await;
        match result {
            Ok(value) => {
                if !ttl.is_zero() {
                    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
                    if cache.len() >= 512 {
                        cache.clear();
                    }
                    cache.insert(full_name.to_owned(), (Instant::now(), value.clone()));
                }
                Ok(value)
            }
            Err(err @ SearchError::RateLimited { .. }) => {
                self.note_rate_limited();
                Err(err)
            }
            Err(err @ SearchError::Authentication(_)) => {
                // 认证失败也暂时熔断一段时间，避免带着失效 Token 连续撞 401。
                self.note_rate_limited();
                Err(err)
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProvider {
        calls: AtomicUsize,
        fail_rate_limit: bool,
    }

    #[async_trait]
    impl GitHubProvider for CountingProvider {
        async fn search_repositories(
            &self,
            _query: &str,
            _page: u32,
            _per_page: u8,
        ) -> Result<SearchPage, SearchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_rate_limit {
                return Err(SearchError::RateLimited {
                    message: "API rate limit exceeded".to_owned(),
                    reset_at: None,
                });
            }
            Ok(SearchPage {
                total_count: 0,
                incomplete_results: false,
                items: Vec::new(),
            })
        }
    }

    fn settings() -> GuardConfig {
        GuardConfig {
            min_interval_ms: 0,
            rate_limit_cooldown_seconds: 120,
            ..GuardConfig::default()
        }
    }

    #[tokio::test]
    async fn cache_hits_do_not_consume_http_calls_and_rate_limit_trips_circuit() {
        let inner = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: true,
        });
        let governed = GovernedProvider::new(inner.clone(), settings());
        let err = governed
            .search_repositories("test", 1, 10)
            .await
            .unwrap_err();
        assert!(matches!(err, SearchError::RateLimited { .. }));
        assert!(governed.stats().circuit_open);
        // 熔断期间第二次直接本地拦截，不再向上游发请求。
        let err2 = governed
            .search_repositories("test-2", 1, 10)
            .await
            .unwrap_err();
        assert!(matches!(err2, SearchError::RateLimited { .. }));
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        assert_eq!(governed.stats().http_requests, 1);
        governed.reset_circuit();
        assert!(!governed.stats().circuit_open);
    }

    #[tokio::test]
    async fn memory_cache_serves_repeated_identical_queries() {
        let inner = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: false,
        });
        let governed = GovernedProvider::new(inner.clone(), settings());
        governed.search_repositories("abc", 1, 10).await.unwrap();
        governed.search_repositories("abc", 1, 10).await.unwrap();
        assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
        assert_eq!(governed.stats().cache_hits, 1);
    }

    #[tokio::test]
    async fn persistent_cache_shares_across_instances_and_respects_limits() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("custom-cache-root");

        // 默认 `new` 即使 GuardConfig.disk_cache_enabled = true 也不写磁盘。
        let inner0 = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: false,
        });
        let g0 = GovernedProvider::new(inner0, settings());
        assert!(g0.stats().disk_cache_dir.is_none());

        let settings = GuardConfig {
            min_interval_ms: 0,
            cache_ttl_seconds: 600,
            disk_cache_enabled: true,
            disk_cache_max_entries: 5,
            ..GuardConfig::default()
        };

        // 实例 1：首次真实查询 2 次，写入磁盘。
        let inner1 = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: false,
        });
        let g1 = GovernedProvider::with_persistent_cache(
            inner1.clone(),
            settings.clone(),
            Some(root.clone()),
        );
        g1.search_repositories("q-alpha", 1, 10).await.unwrap();
        g1.search_repositories("q-beta", 1, 10).await.unwrap();
        assert_eq!(inner1.calls.load(Ordering::SeqCst), 2);
        assert_eq!(g1.stats().disk_cache_entries, 2);

        // 实例 2：模拟全新拉起的 CLI 子进程，相同查询命中磁盘缓存，上游 0 次请求！
        let inner2 = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: false,
        });
        let g2 = GovernedProvider::with_persistent_cache(
            inner2.clone(),
            settings.clone(),
            Some(root.clone()),
        );
        let page = g2.search_repositories("q-alpha", 1, 10).await.unwrap();
        assert_eq!(page.items.len(), 0);
        assert_eq!(
            inner2.calls.load(Ordering::SeqCst),
            0,
            "跨实例磁盘缓存命中时不应再调用上游 GitHub"
        );
        let st2 = g2.stats();
        assert_eq!(st2.disk_cache_hits, 1);
        assert!(st2.disk_cache_bytes > 0);

        // 过期条目不会命中：手动把磁盘条目 stored_at_unix 改老。
        let dir = root.join("search-cache");
        let key = cache_key("q-gamma", 1, 10, "bestmatch");
        let expired = DiskCacheEntry {
            key: key.clone(),
            stored_at_unix: Utc::now().timestamp() - 3600,
            page: SearchPage {
                total_count: 0,
                incomplete_results: false,
                items: Vec::new(),
            },
        };
        fs::write(
            disk_entry_path(&dir, &key),
            serde_json::to_vec(&expired).unwrap(),
        )
        .unwrap();
        assert!(read_disk_entry(&dir, &key, 600).is_none());

        // 清空缓存后磁盘文件一并清空。
        g2.clear_cache();
        assert_eq!(g2.stats().disk_cache_entries, 0);
    }

    #[tokio::test]
    async fn throttle_waits_instead_of_aborting_consecutive_queries() {
        let inner = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: false,
        });
        let governed = GovernedProvider::new(
            inner.clone(),
            GuardConfig {
                min_interval_ms: 40,
                ..settings()
            },
        );
        let start = Instant::now();
        // 两个不同查询都不应被误判为限流而拒绝；第二个会按节流间隔等待。
        governed.search_repositories("q1", 1, 10).await.unwrap();
        governed.search_repositories("q2", 1, 10).await.unwrap();
        assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
        assert!(start.elapsed().as_millis() >= 35, "两次请求应按间隔错开");
        assert!(!governed.stats().circuit_open);
    }

    #[test]
    fn disk_cache_sweep_caps_entries_and_drops_expired_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let now = Utc::now().timestamp();
        for idx in 0..8 {
            let key = format!("k{idx}");
            let entry = DiskCacheEntry {
                key: key.clone(),
                stored_at_unix: now - idx as i64 * 10,
                page: SearchPage {
                    total_count: 0,
                    incomplete_results: false,
                    items: Vec::new(),
                },
            };
            fs::write(
                disk_entry_path(&dir, &key),
                serde_json::to_vec(&entry).unwrap(),
            )
            .unwrap();
        }
        sweep_disk_cache(&dir, 600, 5);
        let (count, _) = disk_cache_metrics(&dir);
        assert!(count <= 5, "容量上限生效，实际 {count}");
    }

    #[tokio::test]
    async fn cross_process_circuit_cooldown_blocks_new_instances_until_reset() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("circuit-root");
        let settings = GuardConfig {
            min_interval_ms: 0,
            rate_limit_cooldown_seconds: 120,
            disk_cache_enabled: true,
            ..GuardConfig::default()
        };

        // 实例 1 触发 GitHub 限流，写入跨进程冷却文件。
        let inner1 = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: true,
        });
        let g1 = GovernedProvider::with_persistent_cache(
            inner1.clone(),
            settings.clone(),
            Some(root.clone()),
        );
        let err = g1.search_repositories("q-first", 1, 10).await.unwrap_err();
        assert!(matches!(err, SearchError::RateLimited { .. }));
        let file = root.join("circuit-cooldown.json");
        assert!(file.exists(), "限流后必须生成跨进程冷却文件");

        // 全新实例 2（模拟新拉起的 CLI / MCP 子进程）：内存冷启动也立即看到熔断冷却，0 次上游请求。
        let inner2 = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            fail_rate_limit: false,
        });
        let g2 = GovernedProvider::with_persistent_cache(
            inner2.clone(),
            settings.clone(),
            Some(root.clone()),
        );
        assert!(
            g2.stats().circuit_open,
            "实例 2 应同步到实例 1 的跨进程熔断冷却"
        );
        assert!(g2.stats().cooldown_remaining_seconds > 0);
        let err2 = g2
            .search_repositories("q-second-uncached", 1, 10)
            .await
            .unwrap_err();
        assert!(matches!(err2, SearchError::RateLimited { .. }));
        assert_eq!(
            inner2.calls.load(Ordering::SeqCst),
            0,
            "跨进程熔断冷却期间新实例不得向外发 GitHub 请求"
        );
        assert_eq!(g2.stats().http_requests, 0);

        // 用户显式手动重置熔断：删除磁盘冷却文件，后续新请求恢复放行。
        g2.reset_circuit();
        assert!(!file.exists(), "手动重置熔断应同步删除跨进程冷却文件");
        assert!(!g2.stats().circuit_open);
        g2.search_repositories("q-second-uncached", 1, 10)
            .await
            .expect("手动重置后实例 2 应恢复请求");
        assert_eq!(inner2.calls.load(Ordering::SeqCst), 1);
    }
}
