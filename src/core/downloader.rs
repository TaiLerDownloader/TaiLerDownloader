use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
#[cfg(feature = "websocket")]
use super::websocket_client::WebSocketClient;
#[cfg(feature = "socket")]
use super::socket_client::SocketClient;
use super::send_message::send_message;
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::OverwritePolicy;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";


/// 出站主机访问策略（SSRF 白名单 / 私有地址封禁）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostPolicy {
    /// 允许访问的主机名/IP 列表；空列表表示不限制（兼容旧行为）。
    /// 支持精确匹配（`example.com`、`127.0.0.1`）与通配子域（`*.example.com`）。
    pub allowlist: Vec<String>,
    /// 是否禁止访问环回、私网、链路本地等私有地址及其解析结果
    pub block_private: bool,
}

impl HostPolicy {
    pub fn from_allowlist(entries: Vec<String>) -> Result<Self, String> {
        if entries.len() > 1024 {
            return Err("too many allowlist entries (max 1024)".to_string());
        }
        let mut normalized = Vec::with_capacity(entries.len());
        for entry in entries {
            let trimmed = entry.trim();
            if trimmed.is_empty()
                || trimmed.len() > 255
                || trimmed.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '?' | '#' | '@' | '\\'))
            {
                return Err(format!("invalid allowlist host entry: {:?}", entry));
            }
            if let Some(suffix) = trimmed.strip_prefix("*.") {
                if suffix.is_empty() || suffix.contains('*') {
                    return Err(format!("invalid allowlist wildcard entry: {:?}", entry));
                }
            }
            normalized.push(trimmed.to_ascii_lowercase());
        }
        Ok(HostPolicy { allowlist: normalized, block_private: false })
    }

    pub(crate) fn normalize_host(host: &str) -> String {
        host.trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .to_ascii_lowercase()
    }

    fn host_matches(pattern: &str, host: &str) -> bool {
        let p = Self::normalize_host(pattern);
        if let Some(suffix) = p.strip_prefix("*.") {
            let suffix_with_dot = format!(".{}", suffix);
            host.len() > suffix_with_dot.len() && host.ends_with(&suffix_with_dot)
        } else {
            host == p
        }
    }

    pub fn host_allowed(&self, host: &str) -> bool {
        if self.allowlist.is_empty() {
            return true;
        }
        let h = Self::normalize_host(host);
        self.allowlist.iter().any(|pattern| Self::host_matches(pattern, &h))
    }

    pub fn is_private_ip(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                let o = v4.octets();
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
                    || v4.is_multicast()
                    || o[0] == 0 // 0.0.0.0/8 "this network"
                    || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
                    || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF protocol assignments
                    || (o[0] == 192 && o[1] == 0 && o[2] == 2) // 192.0.2.0/24 TEST-NET-1
                    || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 192.88.99.0/24 6to4 relay
                    || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18.0.0/15 benchmarking
                    || (o[0] == 198 && o[1] == 51 && o[2] == 100) // 198.51.100.0/24 TEST-NET-2
                    || (o[0] == 203 && o[1] == 0 && o[2] == 113) // 203.0.113.0/24 TEST-NET-3
                    || o[0] >= 240 // 240.0.0.0/4 reserved
            }
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return Self::is_private_ip(IpAddr::V4(v4));
                }
                let seg = v6.segments();
                // IPv4-compatible (::a.b.c.d) 形式
                if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0
                    && (seg[6] != 0 || seg[7] != 0)
                {
                    let v4 = std::net::Ipv4Addr::new(
                        (seg[6] >> 8) as u8,
                        (seg[6] & 0xff) as u8,
                        (seg[7] >> 8) as u8,
                        (seg[7] & 0xff) as u8,
                    );
                    return Self::is_private_ip(IpAddr::V4(v4));
                }
                // NAT64 64:ff9b::/96 内嵌 IPv4
                if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
                    let v4 = std::net::Ipv4Addr::new(
                        (seg[6] >> 8) as u8,
                        (seg[6] & 0xff) as u8,
                        (seg[7] >> 8) as u8,
                        (seg[7] & 0xff) as u8,
                    );
                    return Self::is_private_ip(IpAddr::V4(v4));
                }
                // 6to4 2002::/16 内嵌 IPv4（第 2、3 段）
                if seg[0] == 0x2002 {
                    let v4 = std::net::Ipv4Addr::new(
                        (seg[1] >> 8) as u8,
                        (seg[1] & 0xff) as u8,
                        (seg[2] >> 8) as u8,
                        (seg[2] & 0xff) as u8,
                    );
                    if Self::is_private_ip(IpAddr::V4(v4)) {
                        return true;
                    }
                }
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (seg[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                    || (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                    || (seg[0] & 0xffc0) == 0xfec0 // site-local fec0::/10 (deprecated)
            }
        }
    }

    pub fn validate_host(&self, host: &str) -> Result<(), String> {
        if !self.host_allowed(host) {
            return Err(format!("host '{}' is not in allowlist", host));
        }
        if self.block_private {
            let normalized = Self::normalize_host(host);
            if normalized == "localhost"
                || normalized.ends_with(".localhost")
                || normalized == "metadata.google.internal"
            {
                return Err(format!("host '{}' is a private/local host", host));
            }
            if let Ok(ip) = normalized.parse::<IpAddr>() {
                if Self::is_private_ip(ip) {
                    return Err(format!("host '{}' resolves to a private IP address", host));
                }
            }
        }
        Ok(())
    }

    /// 同步校验 URL 主机名/IP 字面量（不进行 DNS 解析）
    pub fn validate_url_sync(&self, url: &url::Url) -> Result<(), String> {
        let host = url.host_str().ok_or_else(|| "URL missing host".to_string())?;
        self.validate_host(host)
    }

    /// 异步校验 URL，包含 block_private 模式下的 DNS 解析结果检查
    pub async fn validate_url(&self, url: &url::Url) -> Result<(), String> {
        self.validate_url_sync(url)?;
        if !self.block_private {
            return Ok(());
        }
        // host 已是 IP 字面量时 validate_url_sync 已检查
        if url.host_str().and_then(|h| Self::normalize_host(h).parse::<IpAddr>().ok()).is_some() {
            return Ok(());
        }
        let host = url.host_str().ok_or_else(|| "URL missing host".to_string())?;
        let port = url.port_or_known_default().unwrap_or(80);
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::lookup_host((Self::normalize_host(host), port)),
        ).await {
            Ok(Ok(addrs)) => {
                for addr in addrs {
                    if Self::is_private_ip(addr.ip()) {
                        return Err(format!("host '{}' resolves to private IP {}", host, addr.ip()));
                    }
                }
            }
            Ok(Err(e)) => {
                // 解析失败时 fail-closed，避免用错误/空解析结果绕过私网封禁
                return Err(format!("DNS resolution failed while checking host '{}': {}", host, e));
            }
            Err(_) => {
                return Err(format!("DNS resolution timed out while checking host '{}'", host));
            }
        }
        Ok(())
    }

    /// 校验主机并解析为经过策略检查的 SocketAddr 列表（供非 HTTP 回调等直连场景使用）
    pub async fn resolve_checked(&self, host: &str, port: u16) -> Result<Vec<std::net::SocketAddr>, String> {
        self.validate_host(host)?;
        let normalized = Self::normalize_host(host);
        if let Ok(ip) = normalized.parse::<IpAddr>() {
            if self.block_private && Self::is_private_ip(ip) {
                return Err(format!("host '{}' resolves to a private IP address", host));
            }
            return Ok(vec![std::net::SocketAddr::new(ip, port)]);
        }
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::lookup_host((normalized.as_str(), port)),
        ).await {
            Ok(Ok(addrs)) => {
                let addrs: Vec<std::net::SocketAddr> = addrs.collect();
                if addrs.is_empty() {
                    return Err(format!("host '{}' did not resolve to any address", host));
                }
                if self.block_private {
                    for addr in &addrs {
                        if Self::is_private_ip(addr.ip()) {
                            return Err(format!("host '{}' resolves to private IP {}", host, addr.ip()));
                        }
                    }
                }
                Ok(addrs)
            }
            Ok(Err(e)) => Err(format!("failed to resolve host '{}': {}", host, e)),
            Err(_) => Err(format!("DNS resolution timed out while checking host '{}'", host)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadTask {
    pub url: String,
    pub save_path: String,
    pub show_name: String,
    pub id: String,
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
}

pub type ProgressCallback = extern "C" fn(*const std::ffi::c_char, *const std::ffi::c_char);

pub type ResumeState = Arc<std::sync::Mutex<HashMap<String, Vec<(i64, i64)>>>>;

#[derive(Debug, Clone)]
pub struct DownloadConfig {
    pub tasks: Vec<DownloadTask>,
    pub thread_count: usize,
    pub chunk_size_mb: usize,
    pub callback_func: Option<ProgressCallback>,
    pub use_callback_url: bool,
    pub callback_url: Option<String>,
    pub use_socket: Option<bool>,
    pub show_name: String,
    pub user_agent: String,
    pub max_retries: usize,
    pub retry_delay_ms: u64,
    pub max_retry_delay_ms: u64,
    pub speed_limit_bps: u64,
    pub proxy_url: Option<String>,
    pub headers: std::collections::HashMap<String, String>,
    /// 每个下载器独立维护的性能统计监控器
    pub monitor: Arc<PerformanceMonitor>,
    /// stop 后置为 true，用于抑制后续所有回调事件
    pub stopped: Arc<AtomicBool>,
    /// 暂停/中断后的已完成字节区间，按 save_path 记录，用于 Range 断点续传
    pub resume_state: ResumeState,
    /// 当前下载运行使用的取消令牌（供各协议下载器读取）
    pub cancel_token: Option<tokio_util::sync::CancellationToken>,
    /// 出站主机白名单 / 私有地址封禁策略
    pub host_policy: HostPolicy,
    /// 目标文件已存在时的覆盖策略（默认原子覆盖）
    pub overwrite_policy: OverwritePolicy,
    /// 每个 save_path 当前保留的 staging 临时文件路径（用于暂停/失败后的断点续传）
    pub active_staging: Arc<std::sync::Mutex<HashMap<String, std::path::PathBuf>>>,
}

impl DownloadConfig {
    pub fn new(
        tasks: Vec<DownloadTask>,
        thread_count: usize,
        chunk_size_mb: usize,
        callback_func: Option<ProgressCallback>,
        use_callback_url: bool,
        callback_url: Option<String>,
        use_socket: Option<bool>,
        user_agent: String,
        headers: std::collections::HashMap<String, String>,
    ) -> Self {
        DownloadConfig {
            tasks,
            thread_count: if thread_count == 0 { num_cpus::get() * 2 } else { thread_count },
            chunk_size_mb: if chunk_size_mb == 0 { 10 } else { chunk_size_mb },
            callback_func,
            use_callback_url,
            callback_url,
            use_socket,
            show_name: String::new(),
            user_agent,
            max_retries: 3,
            retry_delay_ms: 1000,
            max_retry_delay_ms: 30000,
            speed_limit_bps: 0,
            proxy_url: None,
            headers,
            monitor: Arc::new(PerformanceMonitor::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            resume_state: Arc::new(std::sync::Mutex::new(HashMap::new())),
            cancel_token: None,
            host_policy: HostPolicy::default(),
            overwrite_policy: OverwritePolicy::default(),
            active_staging: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }
}

/// 令牌桶式限速器（同一轮下载的所有分片共享，读取配置中的实时 speed_limit_bps）
pub struct RateLimiter {
    next: tokio::sync::Mutex<tokio::time::Instant>,
}

impl RateLimiter {
    pub fn new() -> Self {
        RateLimiter { next: tokio::sync::Mutex::new(tokio::time::Instant::now()) }
    }

    /// 令牌桶式限速：分段等待并在等待期间重新读取配置，
    /// 使运行中 set_speed_limit（尤其改为 0 解除限速或调大）能迅速生效。
    pub async fn throttle(&self, config: &Arc<RwLock<DownloadConfig>>, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let slice = std::time::Duration::from_millis(50);
        loop {
            let limit = { config.read().await.speed_limit_bps };
            if limit == 0 {
                return;
            }
            let deadline = {
                let mut next = self.next.lock().await;
                let now = tokio::time::Instant::now();
                let start = (*next).max(now);
                let duration = std::time::Duration::from_secs_f64(bytes as f64 / limit as f64);
                let wait_until = start + duration;
                *next = wait_until;
                wait_until
            };
            let now = tokio::time::Instant::now();
            if deadline <= now {
                return;
            }
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    return;
                }
                let current_limit = { config.read().await.speed_limit_bps };
                if current_limit == 0 {
                    // 取消限速：清空历史排期立即放行
                    let mut next = self.next.lock().await;
                    *next = tokio::time::Instant::now();
                    return;
                }
                if current_limit != limit {
                    // 限速变更：重置排期并按新限速重新计算，避免旧的超长等待继续阻塞
                    let mut next = self.next.lock().await;
                    *next = tokio::time::Instant::now();
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                tokio::time::sleep(remaining.min(slice)).await;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadChunk {
    pub start_offset: i64,
    pub end_offset: i64,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum EventType {
    #[serde(rename = "start")]
    Start,
    #[serde(rename = "startOne")]
    StartOne,
    #[serde(rename = "update")]
    Update,
    #[serde(rename = "end")]
    End,
    #[serde(rename = "endOne")]
    EndOne,
    #[serde(rename = "msg")]
    Msg,
    #[serde(rename = "err")]
    Err,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    #[serde(rename = "Type")]
    pub event_type: EventType,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "ShowName")]
    pub show_name: String,
    #[serde(rename = "ID")]
    pub id: String,
}

#[derive(Debug, Clone)]
pub struct ProgressEvent {
    pub total: i64,
    pub downloaded: i64,
}

pub struct HSDownloader {
    pub config: Arc<RwLock<DownloadConfig>>,
    #[cfg(feature = "websocket")]
    pub ws_client: Option<Arc<tokio::sync::Mutex<WebSocketClient>>>,
    #[cfg(not(feature = "websocket"))]
    pub ws_client: Option<Arc<tokio::sync::Mutex<()>>>,
    #[cfg(feature = "socket")]
    pub socket_client: Option<Arc<tokio::sync::Mutex<SocketClient>>>,
    #[cfg(not(feature = "socket"))]
    pub socket_client: Option<Arc<tokio::sync::Mutex<()>>>,
    pub cancel_token: Arc<tokio::sync::Mutex<Option<tokio_util::sync::CancellationToken>>>,
    pub current_task_index: Arc<tokio::sync::Mutex<usize>>,
    pub running: Arc<AtomicBool>,
    pub run_notify: Arc<tokio::sync::Notify>,
    pub started_tasks: Arc<tokio::sync::Mutex<std::collections::HashSet<usize>>>,
    pub completed_tasks: Arc<tokio::sync::Mutex<std::collections::HashSet<usize>>>,
    pub global_started: Arc<AtomicBool>,
    pub monitor: Arc<PerformanceMonitor>,
    /// pause 请求标记：处理 pause 与 start 并发时的窗口竞态
    pub pause_requested: Arc<AtomicBool>,
    /// 记录最近一次启动是否为并行模式，供 resume 延续相同执行语义
    pub last_multiple: Arc<AtomicBool>,
}

impl HSDownloader {
    pub fn merge_headers(global_headers: &std::collections::HashMap<String, String>, task_headers: &std::collections::HashMap<String, String>) -> std::collections::HashMap<String, String> {
        let mut merged = global_headers.clone();
        for (key, value) in task_headers {
            merged.insert(key.clone(), value.clone());
        }
        merged
    }

    pub fn new(config: DownloadConfig) -> Self {
        let monitor = config.monitor.clone();
        let use_callback_url = config.use_callback_url;
        let callback_url = config.callback_url.clone();
        let use_socket = config.use_socket.unwrap_or(false);
        let config = Arc::new(RwLock::new(config));

        let mut ws_client = None;
        let mut socket_client = None;

        if use_callback_url {
            if let Some(callback_url) = callback_url {
                // 回调客户端持有共享配置，在实际发起连接时读取最新的 HostPolicy；
                // 连接推迟到 start_run 时启动，确保调用方已在启动前配置好主机策略。
                #[cfg(feature = "socket")]
                if use_socket {
                    socket_client = Some(Arc::new(tokio::sync::Mutex::new(
                        SocketClient::new(callback_url.clone(), config.clone()),
                    )));
                }
                #[cfg(feature = "websocket")]
                if !use_socket {
                    ws_client = Some(Arc::new(tokio::sync::Mutex::new(
                        WebSocketClient::new(callback_url, config.clone()),
                    )));
                }
                #[cfg(not(feature = "websocket"))]
                let _ = !use_socket;
                #[cfg(not(feature = "socket"))]
                let _ = use_socket;
            }
        }

        HSDownloader {
            config,
            ws_client,
            socket_client,
            cancel_token: Arc::new(tokio::sync::Mutex::new(None)),
            current_task_index: Arc::new(tokio::sync::Mutex::new(0)),
            running: Arc::new(AtomicBool::new(false)),
            run_notify: Arc::new(tokio::sync::Notify::new()),
            started_tasks: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            completed_tasks: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            global_started: Arc::new(AtomicBool::new(false)),
            monitor,
            pause_requested: Arc::new(AtomicBool::new(false)),
            last_multiple: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn get_downloader(tasks: Vec<DownloadTask>, thread_count: usize, chunk_size_mb: usize) -> Self {
        let num_cpus = num_cpus::get();
        let thread_count = if thread_count == 0 { num_cpus * 2 } else { thread_count };
        let chunk_size_mb = if chunk_size_mb == 0 { 10 } else { chunk_size_mb };

        let config = DownloadConfig::new(
            tasks,
            thread_count,
            chunk_size_mb,
            None,
            false,
            None,
            None,
            UA.to_string(),
            std::collections::HashMap::new(),
        );

        Self::new(config)
    }

    pub async fn start_download(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.start_run(false, false).await
    }

    pub async fn start_multiple_downloads(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.start_run(false, true).await
    }

    pub async fn resume_download(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.start_run(true, false).await
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub async fn is_stopped(&self) -> bool {
        self.config.read().await.stopped.load(Ordering::SeqCst)
    }

    async fn wait_until_stopped(&self) {
        loop {
            if !self.running.load(Ordering::SeqCst) {
                return;
            }
            let notified = self.run_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.running.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    async fn start_run(&self, resume: bool, multiple: bool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // 已经 stop 的下载器不允许再次启动（处理 stop 与 spawn 的竞态）
        if self.is_stopped().await {
            return Ok(());
        }
        if self.running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return Err("downloader already running".into());
        }

        let token = tokio_util::sync::CancellationToken::new();
        *self.cancel_token.lock().await = Some(token.clone());
        self.config.write().await.cancel_token = Some(token.clone());

        if resume {
            self.pause_requested.store(false, Ordering::SeqCst);
        } else if self.pause_requested.swap(false, Ordering::SeqCst) {
            // pause 在任务真正启动前到达：立即取消本次启动
            token.cancel();
        }

        // 再次检查 stopped/pause（上述步骤期间可能被并发调用插入）
        if self.is_stopped().await || token.is_cancelled() {
            *self.cancel_token.lock().await = None;
            self.config.write().await.cancel_token = None;
            self.running.store(false, Ordering::SeqCst);
            self.run_notify.notify_waiters();
            return Ok(());
        }

        // 启动远程回调客户端（延迟到此时，确保已验证并应用当前 HostPolicy）
        #[cfg(feature = "websocket")]
        if let Some(ref ws_client) = self.ws_client {
            ws_client.lock().await.start();
        }
        #[cfg(feature = "socket")]
        if let Some(ref socket_client) = self.socket_client {
            socket_client.lock().await.start();
        }

        // 并行/顺序语义：resume 延续首次启动时的模式
        let multiple = if resume {
            self.last_multiple.load(Ordering::SeqCst)
        } else {
            self.last_multiple.store(multiple, Ordering::SeqCst);
            multiple
        };

        if !resume {
            self.started_tasks.lock().await.clear();
            self.completed_tasks.lock().await.clear();
            if let Ok(mut rs) = self.config.read().await.resume_state.lock() {
                rs.clear();
            }
            self.global_started.store(false, Ordering::SeqCst);
        }

        let tasks = {
            let config = self.config.read().await;
            config.tasks.clone()
        };
        let total = tasks.len();
        let completed_snapshot = self.completed_tasks.lock().await.clone();
        let tasks_to_run: Vec<(usize, DownloadTask)> = tasks
            .into_iter()
            .enumerate()
            .filter(|(index, _)| !(resume && completed_snapshot.contains(index)))
            .collect();

        // 没有剩余任务（例如完成后再次 resume）：直接退出，不重复发送 Start/End 事件
        if tasks_to_run.is_empty() {
            *self.cancel_token.lock().await = None;
            self.config.write().await.cancel_token = None;
            self.running.store(false, Ordering::SeqCst);
            self.run_notify.notify_waiters();
            return Ok(());
        }

        if !self.global_started.swap(true, Ordering::SeqCst) {
            let start_name = if multiple { "Start Batch Download" } else { "Start Download" };
            let event = Event {
                event_type: EventType::Start,
                name: start_name.to_string(),
                show_name: "Global".to_string(),
                id: String::new(),
            };
            let _ = send_message(event, HashMap::new(), &self.config, &self.ws_client, &self.socket_client).await;
        }

        let mut join_set = tokio::task::JoinSet::new();

        if multiple {
            for (index, task) in tasks_to_run {
                let emit_start_one = {
                    let mut started = self.started_tasks.lock().await;
                    if started.contains(&index) {
                        false
                    } else {
                        started.insert(index);
                        true
                    }
                };
                let token_clone = token.clone();
                let config = self.config.clone();
                let ws_client = self.ws_client.clone();
                let socket_client = self.socket_client.clone();
                let completed_tasks = self.completed_tasks.clone();

                join_set.spawn(async move {
                    Self::download_task(
                        task,
                        index,
                        total,
                        token_clone,
                        config,
                        ws_client,
                        socket_client,
                        emit_start_one,
                        completed_tasks,
                    ).await
                });
            }
        } else {
            // 顺序下载：单任务按顺序逐个执行（start_download 的既有语义）
            let token_clone = token.clone();
            let config = self.config.clone();
            let ws_client = self.ws_client.clone();
            let socket_client = self.socket_client.clone();
            let completed_tasks = self.completed_tasks.clone();
            let started_tasks = self.started_tasks.clone();
            join_set.spawn(async move {
                for (index, task) in tasks_to_run {
                    if token_clone.is_cancelled() {
                        break;
                    }
                    let emit_start_one = {
                        let mut started = started_tasks.lock().await;
                        if started.contains(&index) {
                            false
                        } else {
                            started.insert(index);
                            true
                        }
                    };
                    Self::download_task(
                        task,
                        index,
                        total,
                        token_clone.clone(),
                        config.clone(),
                        ws_client.clone(),
                        socket_client.clone(),
                        emit_start_one,
                        completed_tasks.clone(),
                    ).await;
                }
            });
        }

        // 启动进度监控上报任务（使用当前下载器独立统计）
        let (progress_done_tx, mut progress_done_rx) = tokio::sync::mpsc::channel::<()>(1);
        let monitor_config = self.config.clone();
        let monitor_ws = self.ws_client.clone();
        let monitor_socket = self.socket_client.clone();
        let monitor_token = token.clone();
        let monitor = self.monitor.clone();
        let monitor_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let mut stats = monitor.get_stats().await;
                        // 兼容旧版 Golang 接口的字段命名 (各语言 Bindings 依赖这两个字段计算进度)
                        if let Some(total_bytes) = stats.get("total_bytes").cloned() {
                            stats.insert("Downloaded".to_string(), total_bytes);
                        }
                        let event = Event {
                            event_type: EventType::Update,
                            name: "Progress Update".to_string(),
                            show_name: "Global".to_string(),
                            id: String::new(),
                        };
                        let _ = send_message(event, stats, &monitor_config, &monitor_ws, &monitor_socket).await;
                    }
                    _ = progress_done_rx.recv() => {
                        break;
                    }
                    _ = monitor_token.cancelled() => {
                        break;
                    }
                }
            }
        });

        let mut task_panic_error: Option<String> = None;

        // 等待所有下载任务完成，或者被取消
        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    // 等待任务响应取消并退出；超时后强制 abort，避免 stop/pause 被挂起
                    let deadline = tokio::time::sleep(std::time::Duration::from_secs(2));
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            res = join_set.join_next() => {
                                match res {
                                    Some(Ok(())) => {}
                                    Some(Err(e)) => {
                                        if !e.is_cancelled() {
                                            eprintln!("Task failed: {:?}", e);
                                        }
                                    }
                                    None => break,
                                }
                            }
                            _ = &mut deadline => {
                                join_set.abort_all();
                                while join_set.join_next().await.is_some() {}
                                break;
                            }
                        }
                    }
                    break;
                }
                res = join_set.join_next() => {
                    match res {
                        Some(Ok(())) => {}
                        Some(Err(e)) => {
                            if !e.is_cancelled() {
                                eprintln!("Task failed: {:?}", e);
                                if e.is_panic() {
                                    task_panic_error = Some(format!("Task panicked: {:?}", e));
                                }
                            }
                        }
                        None => break,
                    }
                }
            }
        }

        // 停止进度监控
        let _ = progress_done_tx.send(()).await;
        let _ = monitor_handle.await;

        if !token.is_cancelled() {
            if let Some(err_msg) = task_panic_error {
                let event = Event {
                    event_type: EventType::Err,
                    name: "Error".to_string(),
                    show_name: "Global".to_string(),
                    id: String::new(),
                };
                let mut data = HashMap::new();
                data.insert("Error".to_string(), serde_json::Value::String(err_msg));
                let _ = send_message(event, data, &self.config, &self.ws_client, &self.socket_client).await;
            }

            let end_event = Event {
                event_type: EventType::End,
                name: if multiple { "End Batch Download".to_string() } else { "End All Downloads".to_string() },
                show_name: "Global".to_string(),
                id: String::new(),
            };

            let _ = send_message(end_event, HashMap::new(), &self.config, &self.ws_client, &self.socket_client).await;
        }

        self.monitor.print_stats().await;

        *self.cancel_token.lock().await = None;
        self.config.write().await.cancel_token = None;
        self.running.store(false, Ordering::SeqCst);
        self.run_notify.notify_waiters();

        Ok(())
    }

    #[allow(unused_assignments)]
    async fn download_task(
        task: DownloadTask,
        index: usize,
        total: usize,
        token: tokio_util::sync::CancellationToken,
        config: Arc<RwLock<DownloadConfig>>,
        #[cfg(feature = "websocket")] ws_client: Option<Arc<Mutex<WebSocketClient>>>,
        #[cfg(not(feature = "websocket"))] ws_client: Option<Arc<Mutex<()>>>,
        #[cfg(feature = "socket")] socket_client: Option<Arc<Mutex<SocketClient>>>,
        #[cfg(not(feature = "socket"))] socket_client: Option<Arc<Mutex<()>>>,
        emit_start_one: bool,
        completed_tasks: Arc<tokio::sync::Mutex<std::collections::HashSet<usize>>>,
    ) {
        if token.is_cancelled() {
            return;
        }

        if emit_start_one {
            let start_event = Event {
                event_type: EventType::StartOne,
                name: "Start One Download".to_string(),
                show_name: task.show_name.clone(),
                id: task.id.clone(),
            };

            let mut data = HashMap::new();
            data.insert("URL".to_string(), serde_json::Value::String(task.url.clone()));
            data.insert("SavePath".to_string(), serde_json::Value::String(task.save_path.clone()));
            data.insert("ShowName".to_string(), serde_json::Value::String(task.show_name.clone()));
            data.insert("Index".to_string(), serde_json::Value::Number(serde_json::Number::from(index + 1)));
            data.insert("Total".to_string(), serde_json::Value::Number(serde_json::Number::from(total)));

            if let Err(e) = send_message(start_event, data, &config, &ws_client, &socket_client).await {
                eprintln!("Failed to send start event: {:?}", e);
            }
        }

        let mut succeeded = false;
        let err: Option<Box<dyn std::error::Error + Send + Sync>> = {
            let (max_retries, retry_delay_ms, max_retry_delay_ms) = {
                let cfg = config.read().await;
                (cfg.max_retries, cfg.retry_delay_ms, cfg.max_retry_delay_ms)
            };

            let mut current_retry = 0;
            let mut delay = retry_delay_ms;
            let mut last_error: Option<Box<dyn std::error::Error + Send + Sync>> = None;

            loop {
                if token.is_cancelled() {
                    last_error = None;
                    break;
                }
                let mut downloader = super::get_downloader::get_downloader_for_task(config.clone(), &task).await;
                let result = downloader.download(&task).await;

                match result {
                    Ok(()) => {
                        succeeded = true;
                        if current_retry > 0 && !token.is_cancelled() {
                            let retry_event = Event {
                                event_type: EventType::Msg,
                                name: "Retry Success".to_string(),
                                show_name: task.show_name.clone(),
                                id: task.id.clone(),
                            };
                            let mut retry_data = HashMap::new();
                            retry_data.insert("Text".to_string(), serde_json::Value::String(format!("Retry {} succeeded", current_retry)));
                            let _ = send_message(retry_event, retry_data, &config, &ws_client, &socket_client).await;
                        }
                        last_error = None;
                        break;
                    }
                    Err(e) => {
                        if token.is_cancelled() {
                            last_error = None;
                            break;
                        }
                        last_error = Some(e);
                        current_retry += 1;

                        if current_retry > max_retries {
                            break;
                        }

                        let retry_event = Event {
                            event_type: EventType::Msg,
                            name: "Retry Download".to_string(),
                            show_name: task.show_name.clone(),
                            id: task.id.clone(),
                        };
                        let mut retry_data = HashMap::new();
                        retry_data.insert("Text".to_string(), serde_json::Value::String(format!("Retry {} failed, retrying in {}ms (max {})", current_retry, delay, max_retries)));
                        let _ = send_message(retry_event, retry_data, &config, &ws_client, &socket_client).await;

                        tokio::select! {
                            _ = tokio::time::sleep(tokio::time::Duration::from_millis(delay)) => {}
                            _ = token.cancelled() => {
                                last_error = None;
                                break;
                            }
                        }

                        delay = delay.saturating_mul(2).min(max_retry_delay_ms);
                    }
                }
            }

            if let Some(ref e) = last_error {
                eprintln!("Download failed [{}] (retried {} times): {:?}", task.show_name, max_retries, e);
            }
            last_error
        };

        if succeeded {
            completed_tasks.lock().await.insert(index);
        }

        if token.is_cancelled() {
            return;
        }

        let mut end_data = HashMap::new();
        end_data.insert("URL".to_string(), serde_json::Value::String(task.url));
        end_data.insert("SavePath".to_string(), serde_json::Value::String(task.save_path));
        end_data.insert("ShowName".to_string(), serde_json::Value::String(task.show_name.clone()));
        end_data.insert("Index".to_string(), serde_json::Value::Number(serde_json::Number::from(index + 1)));
        end_data.insert("Total".to_string(), serde_json::Value::Number(serde_json::Number::from(total)));

        if let Some(e) = err {
            if !token.is_cancelled() {
                let error_event = Event {
                    event_type: EventType::Err,
                    name: "Error".to_string(),
                    show_name: task.show_name.clone(),
                    id: task.id.clone(),
                };
                let mut error_data = HashMap::new();
                let error_msg = format!("Download failed: {}", Self::format_error(&e));
                error_data.insert("Error".to_string(), serde_json::Value::String(error_msg));

                let _ = send_message(error_event, error_data, &config, &ws_client, &socket_client).await;
            }
        }

        let end_event = Event {
            event_type: EventType::EndOne,
            name: "End One Download".to_string(),
            show_name: task.show_name,
            id: task.id,
        };

        let _ = send_message(end_event, end_data, &config, &ws_client, &socket_client).await;
    }

    fn format_error(e: &Box<dyn std::error::Error + Send + Sync>) -> String {
        let error_str = e.to_string();
        if error_str.contains("status code: 502") {
            return "Server returned 502 Bad Gateway - server may be overloaded or under maintenance, please retry later".to_string();
        } else if error_str.contains("status code: 503") {
            return "Server returned 503 Service Unavailable - service temporarily unavailable, please retry later".to_string();
        } else if error_str.contains("status code: 504") {
            return "Server returned 504 Gateway Timeout - server response timeout, please check network or retry later".to_string();
        } else if error_str.contains("status code: 404") {
            return "Server returned 404 Not Found - file does not exist or link has expired".to_string();
        } else if error_str.contains("status code: 403") {
            return "Server returned 403 Forbidden - no access permission, may require authentication or proxy".to_string();
        } else if error_str.contains("Connection refused") {
            return "Connection refused - server rejected connection, possibly wrong port or service not started".to_string();
        } else if error_str.contains("Connection reset") {
            return "Connection reset - server unexpectedly closed connection, possibly unstable network or overloaded server".to_string();
        } else if error_str.contains("Timeout") || error_str.contains("timed out") {
            return "Request timeout - network connection timeout, please check network status or retry later".to_string();
        } else if error_str.contains("No route to host") {
            return "No route to host - please check network connection or target address".to_string();
        } else if error_str.contains("StorageFull") || error_str.contains("No space left") {
            return "Insufficient disk space - please free up disk space and retry".to_string();
        } else if error_str.contains("Permission denied") {
            return "Permission denied - cannot write to target path, please check file permissions".to_string();
        } else if error_str.contains("Not Found") || error_str.contains("does not exist") {
            return "File not found - please check if URL is correct".to_string();
        }
        error_str
    }

    pub async fn pause_download(&self) {
        self.pause_requested.store(true, Ordering::SeqCst);
        // 处理 start_run 正在写入 cancel_token 的竞态窗口
        for _ in 0..100 {
            let token = self.cancel_token.lock().await.clone();
            if let Some(token) = token {
                token.cancel();
                break;
            }
            if !self.running.load(Ordering::SeqCst) {
                // 可能尚未启动；短暂等待让并发 start_run 观察到 pause_requested
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                if !self.running.load(Ordering::SeqCst) {
                    break;
                }
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
        self.wait_until_stopped().await;

        if !self.is_stopped().await {
            let event = Event {
                event_type: EventType::Msg,
                name: "Pause".to_string(),
                show_name: "Global".to_string(),
                id: String::new(),
            };

            let mut data = HashMap::new();
            data.insert("Text".to_string(), serde_json::Value::String("Download paused".to_string()));

            let _ = send_message(event, data, &self.config, &self.ws_client, &self.socket_client).await;
        }
    }

    pub async fn stop_download(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // 先抑制后续事件，再取消任务并等待清理完成
        {
            let cfg = self.config.read().await;
            cfg.stopped.store(true, Ordering::SeqCst);
        }

        let token = self.cancel_token.lock().await.clone();
        if let Some(token) = token {
            token.cancel();
        }
        self.wait_until_stopped().await;

        // 清理未完成的 staging 临时文件与续传状态（stop 为终止语义）
        {
            let (active_staging, resume_state) = {
                let cfg = self.config.read().await;
                (cfg.active_staging.clone(), cfg.resume_state.clone())
            };
            let mut map = active_staging.lock().unwrap_or_else(|e| e.into_inner());
            for (_, path) in map.drain() {
                let _ = std::fs::remove_file(path);
            }
            if let Ok(mut rs) = resume_state.lock() {
                rs.clear();
            }
        }

        // 关闭网络连接
        #[cfg(feature = "websocket")]
        if let Some(ref ws_client) = self.ws_client {
            let client = ws_client.lock().await;
            client.close();
        }

        #[cfg(feature = "socket")]
        if let Some(ref socket_client) = self.socket_client {
            let client = socket_client.lock().await;
            client.close();
        }

        Ok(())
    }

    pub async fn get_snapshot(&self, _task_id: &str) -> Option<HashMap<String, serde_json::Value>> {
        Some(self.monitor.get_stats().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // ── merge_headers ──

    #[test]
    fn test_merge_headers_global_only() {
        let mut global = HashMap::new();
        global.insert("User-Agent".to_string(), "test".to_string());
        let task = HashMap::new();
        let merged = HSDownloader::merge_headers(&global, &task);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged.get("User-Agent").unwrap(), "test");
    }

    #[test]
    fn test_merge_headers_task_overrides_global() {
        let mut global = HashMap::new();
        global.insert("X-Custom".to_string(), "global".to_string());
        let mut task = HashMap::new();
        task.insert("X-Custom".to_string(), "task".to_string());
        let merged = HSDownloader::merge_headers(&global, &task);
        assert_eq!(merged.get("X-Custom").unwrap(), "task");
    }

    #[test]
    fn test_merge_headers_task_only() {
        let global = HashMap::new();
        let mut task = HashMap::new();
        task.insert("X-Task".to_string(), "value".to_string());
        let merged = HSDownloader::merge_headers(&global, &task);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged.get("X-Task").unwrap(), "value");
    }

    #[test]
    fn test_merge_headers_combined() {
        let mut global = HashMap::new();
        global.insert("Global".to_string(), "g".to_string());
        let mut task = HashMap::new();
        task.insert("Task".to_string(), "t".to_string());
        let merged = HSDownloader::merge_headers(&global, &task);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged.get("Global").unwrap(), "g");
        assert_eq!(merged.get("Task").unwrap(), "t");
    }

    #[test]
    fn test_merge_headers_empty() {
        let global = HashMap::new();
        let task = HashMap::new();
        let merged = HSDownloader::merge_headers(&global, &task);
        assert!(merged.is_empty());
    }

    #[test]
    fn test_merge_headers_multiple_overrides() {
        let mut global = HashMap::new();
        global.insert("A".to_string(), "a_global".to_string());
        global.insert("B".to_string(), "b_global".to_string());
        global.insert("C".to_string(), "c".to_string());
        let mut task = HashMap::new();
        task.insert("A".to_string(), "a_task".to_string());
        task.insert("B".to_string(), "b_task".to_string());
        let merged = HSDownloader::merge_headers(&global, &task);
        assert_eq!(merged.get("A").unwrap(), "a_task");
        assert_eq!(merged.get("B").unwrap(), "b_task");
        assert_eq!(merged.get("C").unwrap(), "c");
    }

    // ── format_error ──

    #[test]
    fn test_format_error_404() {
        let err: Box<dyn std::error::Error + Send + Sync> = "HTTP status code: 404".into();
        let msg = HSDownloader::format_error(&err);
        assert!(msg.contains("404"));
        assert!(msg.contains("Not Found"));
    }

    #[test]
    fn test_format_error_403() {
        let err: Box<dyn std::error::Error + Send + Sync> = "HTTP status code: 403".into();
        let msg = HSDownloader::format_error(&err);
        assert!(msg.contains("403"));
        assert!(msg.contains("Forbidden"));
    }

    #[test]
    fn test_format_error_502() {
        let err: Box<dyn std::error::Error + Send + Sync> = "status code: 502".into();
        let msg = HSDownloader::format_error(&err);
        assert!(msg.contains("502"));
    }

    #[test]
    fn test_format_error_connection_refused() {
        let err: Box<dyn std::error::Error + Send + Sync> = "Connection refused".into();
        let msg = HSDownloader::format_error(&err);
        assert!(msg.contains("Connection refused"));
    }

    #[test]
    fn test_format_error_timeout() {
        let err: Box<dyn std::error::Error + Send + Sync> = "operation timed out".into();
        let msg = HSDownloader::format_error(&err);
        assert!(msg.contains("timeout"));
    }

    #[test]
    fn test_format_error_generic() {
        let err: Box<dyn std::error::Error + Send + Sync> = "Some random error".into();
        let msg = HSDownloader::format_error(&err);
        assert_eq!(msg, "Some random error");
    }

    #[tokio::test]
    async fn test_stopped_downloader_does_not_start() {
        let task = DownloadTask {
            url: "http://127.0.0.1:1/never.bin".to_string(),
            save_path: "/tmp/tld_stopped_should_not_exist.bin".to_string(),
            show_name: "test".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        let config = DownloadConfig::new(
            vec![task], 1, 1, None, false, None, None, UA.to_string(), HashMap::new()
        );
        let downloader = HSDownloader::new(config);
        downloader.config.read().await.stopped.store(true, Ordering::SeqCst);
        downloader.start_download().await.unwrap();
        assert!(!downloader.is_running(), "stopped 下载器不应进入运行状态");
        assert!(!std::path::Path::new("/tmp/tld_stopped_should_not_exist.bin").exists());
    }

    #[test]
    fn test_host_policy_allowlist_matching() {
        let policy = HostPolicy::from_allowlist(vec![
            "example.com".to_string(),
            "*.cdn.example.org".to_string(),
            "127.0.0.1".to_string(),
        ]).unwrap();
        assert!(policy.host_allowed("example.com"));
        assert!(policy.host_allowed("EXAMPLE.COM"));
        assert!(policy.host_allowed("a.cdn.example.org"));
        assert!(policy.host_allowed("127.0.0.1"));
        assert!(!policy.host_allowed("example.com.evil.com"));
        assert!(!policy.host_allowed("cdn.example.org"));
        assert!(!policy.host_allowed("evil.com"));

        let empty = HostPolicy::default();
        assert!(empty.host_allowed("anything.example"));
    }

    #[test]
    fn test_host_policy_rejects_invalid_allowlist_entries() {
        assert!(HostPolicy::from_allowlist(vec!["http://example.com".to_string()]).is_err());
        assert!(HostPolicy::from_allowlist(vec!["bad host".to_string()]).is_err());
        assert!(HostPolicy::from_allowlist(vec!["*.".to_string()]).is_err());
        assert!(HostPolicy::from_allowlist(vec!["".to_string()]).is_err());
    }

    #[test]
    fn test_host_policy_block_private() {
        let policy = HostPolicy { allowlist: vec![], block_private: true };
        assert!(policy.validate_host("localhost").is_err());
        assert!(policy.validate_host("foo.localhost").is_err());
        assert!(policy.validate_host("127.0.0.1").is_err());
        assert!(policy.validate_host("10.1.2.3").is_err());
        assert!(policy.validate_host("172.16.0.1").is_err());
        assert!(policy.validate_host("192.168.1.1").is_err());
        assert!(policy.validate_host("169.254.169.254").is_err());
        assert!(policy.validate_host("100.64.0.1").is_err());
        assert!(policy.validate_host("::1").is_err());
        assert!(policy.validate_host("fe80::1").is_err());
        assert!(policy.validate_host("fd00::1").is_err());
        assert!(policy.validate_host("::ffff:127.0.0.1").is_err());
        assert!(policy.validate_host("0.1.2.3").is_err());
        assert!(policy.validate_host("192.0.2.1").is_err());
        assert!(policy.validate_host("198.51.100.7").is_err());
        assert!(policy.validate_host("203.0.113.9").is_err());
        assert!(policy.validate_host("240.0.0.1").is_err());
        assert!(policy.validate_host("fec0::1").is_err());
        assert!(policy.validate_host("2002:7f00:0001::1").is_err()); // 6to4 embedding 127.0.0.1
        assert!(policy.validate_host("64:ff9b::c0a8:0101").is_err()); // NAT64 embedding 192.168.1.1
        assert!(policy.validate_host("8.8.8.8").is_ok());
        assert!(policy.validate_host("93.184.216.34").is_ok());
        assert!(policy.validate_host("example.com").is_ok());
    }

    #[tokio::test]
    async fn test_rate_limiter_reacts_to_runtime_limit_change() {
        let task = DownloadTask {
            url: "http://127.0.0.1:1/never.bin".to_string(),
            save_path: "/tmp/tld_rate_change.bin".to_string(),
            show_name: "test".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        let config = Arc::new(RwLock::new(DownloadConfig::new(
            vec![task], 1, 1, None, false, None, None, UA.to_string(), HashMap::new(),
        )));
        config.write().await.speed_limit_bps = 1;
        let limiter = Arc::new(RateLimiter::new());
        let cfg2 = config.clone();
        let lim2 = limiter.clone();
        let handle = tokio::spawn(async move {
            lim2.throttle(&cfg2, 1000).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        config.write().await.speed_limit_bps = 0;
        let finished = tokio::time::timeout(std::time::Duration::from_millis(800), handle).await;
        assert!(finished.is_ok(), "运行中改限速为 0 应立即解除限速等待");
    }

    #[tokio::test]
    async fn test_validate_url_dns_failure_is_fail_closed() {
        let policy = HostPolicy { allowlist: vec![], block_private: true };
        let url = url::Url::parse("http://nonexistent-host-for-tld.invalid/").unwrap();
        assert!(policy.validate_url(&url).await.is_err(), "DNS 解析失败时 block_private 应 fail-closed");
    }

    #[tokio::test]
    async fn test_pause_requested_before_start_aborts_start() {
        let task = DownloadTask {
            url: "http://127.0.0.1:1/never.bin".to_string(),
            save_path: "/tmp/tld_pause_should_not_exist.bin".to_string(),
            show_name: "test".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        let config = DownloadConfig::new(
            vec![task], 1, 1, None, false, None, None, UA.to_string(), HashMap::new()
        );
        let downloader = HSDownloader::new(config);
        downloader.pause_requested.store(true, Ordering::SeqCst);
        downloader.start_download().await.unwrap();
        assert!(!downloader.is_running());
        assert!(!std::path::Path::new("/tmp/tld_pause_should_not_exist.bin").exists());
    }
}
