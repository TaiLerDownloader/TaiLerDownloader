use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, RwLock};
use futures::StreamExt;
use reqwest::{Client, header::{HeaderMap, HeaderValue, CONTENT_LENGTH, CONTENT_RANGE, RANGE, USER_AGENT, ACCEPT, ACCEPT_LANGUAGE, ACCEPT_ENCODING, CACHE_CONTROL, LOCATION}};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadChunk, DownloadConfig, HostPolicy, RateLimiter, UA};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{check_target_for_write, open_download_file_rw, validate_file_size, validate_save_path, OverwritePolicy, StagedFile};

const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// 等待响应头的超时时间，防止服务端接受连接后长时间不返回响应
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// 客户端缓存上限，避免频繁切换代理 URL 造成无界内存增长
const MAX_CLIENT_CACHE_ENTRIES: usize = 32;

/// 按代理地址缓存的 HTTP 客户端（空字符串代表直连/禁用系统代理）
static CLIENT_CACHE: once_cell::sync::Lazy<tokio::sync::Mutex<std::collections::HashMap<String, Client>>> =
    once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(std::collections::HashMap::new()));

/// 校验代理 URL：仅允许 http/https 代理，拒绝其他 scheme 与非法地址。
pub(crate) fn validate_proxy_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 2048 || trimmed.chars().any(|c| c.is_control()) {
        return Err("Invalid proxy URL: contains control characters or is too long".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("Invalid proxy URL: {}", e))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Unsupported proxy scheme '{}': only http/https proxies are supported",
                other
            ))
        }
    }
    if parsed.host_str().map(|h| h.is_empty()).unwrap_or(true) {
        return Err("Invalid proxy URL: missing host".to_string());
    }
    if parsed.port() == Some(0) {
        return Err("Invalid proxy URL: invalid port".to_string());
    }
    Ok(trimmed.to_string())
}

/// 校验 HTTP(S) 下载 URL，仅允许 http/https 且必须包含 host。
pub(crate) fn validate_http_url(raw: &str) -> Result<url::Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 || trimmed.chars().any(|c| c.is_control()) {
        return Err("Invalid URL: empty, too long, or contains control characters".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|e| format!("Invalid URL: {}", e))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("Unsupported URL scheme '{}': only http/https are supported", other)),
    }
    if parsed.host_str().map(|h| h.is_empty()).unwrap_or(true) {
        return Err("Invalid URL: missing host".to_string());
    }
    Ok(parsed)
}

/// 每次请求最多跟随的重定向次数
const MAX_REDIRECTS: usize = 10;

/// 校验目标 URL 是否满足当前下载器的主机访问策略（SSRF 白名单/私有地址封禁）。
pub(crate) async fn validate_url_policy(
    config: &Arc<RwLock<DownloadConfig>>,
    url: &url::Url,
) -> Result<(), String> {
    let policy = config.read().await.host_policy.clone();
    policy.validate_url(url).await
}

fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host_str().map(|h| h.to_ascii_lowercase()) == b.host_str().map(|h| h.to_ascii_lowercase())
        && a.port_or_known_default() == b.port_or_known_default()
}

fn is_safe_redirect_header(name: &reqwest::header::HeaderName) -> bool {
    matches!(
        name.as_str(),
        "user-agent" | "accept" | "accept-language" | "accept-encoding" | "cache-control" | "range"
    )
}

/// 发送请求：在取消令牌/超时约束下发送，并手动跟随重定向。
/// 跨域重定向时剥离自定义与鉴权类 header（仅保留安全默认头与 Range），
/// 拒绝 https -> http 降级与非法 scheme，并在每一跳重新校验主机策略。
pub(crate) async fn send_request_with_redirects(
    client: &Client,
    method: http::Method,
    url: &str,
    mut headers: HeaderMap,
    token: &CancellationToken,
    config: &Arc<RwLock<DownloadConfig>>,
) -> Result<reqwest::Response, Box<dyn std::error::Error + Send + Sync>> {
    let mut current_url = validate_http_url(url)?;
    validate_url_policy(config, &current_url).await?;
    let mut method = method;
    let mut redirects = 0usize;

    loop {
        let request = client
            .request(method.clone(), current_url.as_str())
            .headers(headers.clone());
        let response = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(RESPONSE_TIMEOUT, request.send()) => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => return Err("request timed out".into()),
            }
        };

        let status = response.status();
        if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        if redirects >= MAX_REDIRECTS {
            return Err(format!("Too many redirects (limit {})", MAX_REDIRECTS).into());
        }
        let location = match response.headers().get(LOCATION).and_then(|v| v.to_str().ok()) {
            Some(l) => l.to_string(),
            None => return Ok(response),
        };
        let next_url = current_url
            .join(&location)
            .map_err(|e| format!("Invalid redirect location: {}", e))?;
        if !matches!(next_url.scheme(), "http" | "https")
            || next_url.host_str().map(|h| h.is_empty()).unwrap_or(true)
        {
            return Err(format!("Refusing redirect to unsupported URL scheme: {}", next_url.scheme()).into());
        }
        if current_url.scheme() == "https" && next_url.scheme() == "http" {
            return Err("Refusing insecure redirect from https to http".into());
        }
        if !same_origin(&current_url, &next_url) {
            headers.retain(|name, _| is_safe_redirect_header(name));
        }
        if status.as_u16() == 303 && method != http::Method::HEAD {
            method = http::Method::GET;
        }
        validate_url_policy(config, &next_url).await?;
        current_url = next_url;
        redirects += 1;
    }
}

/// 在建立连接的真实 DNS 解析阶段应用私网封禁：
/// 解析结果中只要包含私网/环回/链路本地等地址就整体拒绝（fail-closed），
/// 从而消除“预校验解析”与“实际连接解析”之间的 DNS rebinding 窗口。
struct PolicyAwareResolver {
    block_private: bool,
}

async fn resolve_with_policy(
    host: String,
    block_private: bool,
) -> Result<reqwest::dns::Addrs, Box<dyn std::error::Error + Send + Sync>> {
    let resolved = tokio::net::lookup_host((host.as_str(), 0))
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
    let addrs: Vec<std::net::SocketAddr> = resolved.collect();
    if addrs.is_empty() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("DNS resolution for '{}' returned no addresses", host),
        )) as Box<dyn std::error::Error + Send + Sync>);
    }
    if block_private {
        for addr in &addrs {
            if HostPolicy::is_private_ip(addr.ip()) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "host '{}' resolved to private IP {} (blocked by host policy)",
                        host,
                        addr.ip()
                    ),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
        }
    }
    Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
}

impl reqwest::dns::Resolve for PolicyAwareResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let block_private = self.block_private;
        let host = name.as_str().to_string();
        Box::pin(async move { resolve_with_policy(host, block_private).await })
    }
}

/// 获取可复用的 HTTP Client（Chrome 133 TLS 指纹），按代理与私网封禁策略缓存
pub(crate) async fn get_client_with_policy(
    proxy_url: Option<&str>,
    block_private: bool,
) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
    let proxy_key = validate_proxy_url(proxy_url.unwrap_or(""))?;
    // 代理模式下目标主机由代理侧解析，客户端 DNS 层封禁无法约束目标 IP；
    // 为避免代理成为 DNS rebinding / 私网访问绕过路径，block_private 与代理组合直接拒绝。
    if block_private && !proxy_key.is_empty() {
        return Err(
            "proxy cannot be combined with block_private host policy (would bypass DNS rebinding protection)"
                .into(),
        );
    }
    let cache_key = format!("{}|block_private={}", proxy_key, block_private);
    {
        let cache = CLIENT_CACHE.lock().await;
        if let Some(client) = cache.get(&cache_key) {
            return Ok(client.clone());
        }
    }

    use rquest_util::Emulation;

    let mut builder = Client::builder()
        .emulation(Emulation::Chrome133)
        .connect_timeout(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_nodelay(true)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(PolicyAwareResolver { block_private })
        .no_proxy();

    if !proxy_key.is_empty() {
        let proxy = reqwest::Proxy::all(&proxy_key)
            .map_err(|e| format!("Invalid proxy URL '{}': {}", proxy_key, e))?;
        builder = builder.proxy(proxy);
    }

    let client = builder.build().map_err(|e| format!("Failed to create HTTP client: {}", e))?;
    let mut cache = CLIENT_CACHE.lock().await;
    if cache.len() >= MAX_CLIENT_CACHE_ENTRIES {
        if let Some(evict_key) = cache.keys().next().cloned() {
            cache.remove(&evict_key);
        }
    }
    cache.insert(cache_key, client.clone());
    Ok(client)
}

/// 根据配置中的主机策略获取 HTTP Client
pub(crate) async fn get_client_for_config(
    config: &Arc<RwLock<DownloadConfig>>,
    proxy_url: Option<&str>,
) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
    let block_private = config.read().await.host_policy.block_private;
    get_client_with_policy(proxy_url, block_private).await
}

/// 向后兼容的客户端获取入口（不启用私网解析封禁）
#[allow(dead_code)]
pub(crate) async fn get_client(proxy_url: Option<&str>) -> Result<Client, Box<dyn std::error::Error + Send + Sync>> {
    get_client_with_policy(proxy_url, false).await
}

/// 构建统一请求头：默认头 + 自定义 UA + 全局 headers + 任务 headers（任务级覆盖全局级）
pub(crate) async fn build_request_headers(
    config: &Arc<RwLock<DownloadConfig>>,
    task: &DownloadTask,
    range: Option<(i64, i64)>,
) -> Result<HeaderMap, Box<dyn std::error::Error + Send + Sync>> {
    let (user_agent, global_headers) = {
        let cfg = config.read().await;
        (cfg.user_agent.clone(), cfg.headers.clone())
    };

    let mut headers = HeaderMap::new();
    let ua = if user_agent.trim().is_empty() { UA } else { user_agent.as_str() };
    let ua_value = HeaderValue::from_str(ua).unwrap_or_else(|_| HeaderValue::from_static(UA));
    headers.insert(USER_AGENT, ua_value);
    headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));

    // 自定义 headers 先写入，随后强制写入 Range，防止调用方 headers 覆盖分片范围导致数据错位
    for (key, value) in global_headers {
        if let (Ok(name), Ok(val)) = (key.parse::<reqwest::header::HeaderName>(), value.parse::<reqwest::header::HeaderValue>()) {
            headers.insert(name, val);
        }
    }
    for (key, value) in &task.headers {
        if let (Ok(name), Ok(val)) = (key.parse::<reqwest::header::HeaderName>(), value.parse::<reqwest::header::HeaderValue>()) {
            headers.insert(name, val);
        }
    }
    if let Some((start, end)) = range {
        if start < 0 || end < start {
            return Err(format!("Invalid byte range: {}-{}", start, end).into());
        }
        headers.insert(RANGE, HeaderValue::from_str(&format!("bytes={}-{}", start, end))?);
    }

    Ok(headers)
}

pub(crate) async fn current_proxy(config: &Arc<RwLock<DownloadConfig>>) -> Option<String> {
    config.read().await.proxy_url.clone()
}

fn parse_content_range(value: &str) -> Option<(i64, i64, Option<i64>)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<i64>().ok()?;
    let end = end_s.trim().parse::<i64>().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<i64>().ok()?)
    };
    Some((start, end, total))
}

fn merge_ranges(mut ranges: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    ranges.retain(|(s, e)| *e >= *s);
    ranges.sort_by_key(|(s, _)| *s);
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 + 1 {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

/// Buffer Pool for memory reuse
pub struct BufferPool {
    pool: crossbeam::queue::SegQueue<Vec<u8>>,
    chunk_size: usize,
}

impl BufferPool {
    pub fn new(chunk_size: usize, initial_count: usize) -> Self {
        let pool = crossbeam::queue::SegQueue::new();
        for _ in 0..initial_count {
            pool.push(vec![0; chunk_size]);
        }
        BufferPool { pool, chunk_size }
    }

    pub fn get(&self) -> Vec<u8> {
        self.pool.pop().unwrap_or_else(|| vec![0; self.chunk_size])
    }

    pub fn put(&self, buffer: Vec<u8>) {
        if buffer.len() == self.chunk_size {
            self.pool.push(buffer);
        }
    }
}

/// Global Buffer Pool (reserved for future optimization)
#[allow(dead_code)]
static BUFFER_POOL: once_cell::sync::Lazy<BufferPool> = once_cell::sync::Lazy::new(|| {
    BufferPool::new(64 * 1024, 256) // 64KB buffer, 256 initial
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadSnapshot {
    #[serde(rename = "downloaded")]
    pub downloaded: i64,
    #[serde(rename = "total_size")]
    pub total_size: i64,
    #[serde(rename = "progress_percentage")]
    pub progress_percentage: f64,
    #[serde(rename = "is_finished")]
    pub is_finished: bool,
    #[serde(rename = "error_message")]
    pub error_message: Option<String>,
    #[serde(rename = "current_speed_bps")]
    pub current_speed_bps: f64,
    #[serde(rename = "average_speed_bps")]
    pub average_speed_bps: f64,
    #[serde(rename = "elapsed_seconds")]
    pub elapsed_seconds: f64,
}

pub struct DownloadStatus {
    total_size: i64,
    downloaded: Arc<RwLock<i64>>,
    error_message: Arc<RwLock<Option<String>>>,
    start_time: Instant,
}

impl DownloadStatus {
    pub fn new(total_size: i64) -> Self {
        DownloadStatus {
            total_size,
            downloaded: Arc::new(RwLock::new(0)),
            error_message: Arc::new(RwLock::new(None)),
            start_time: Instant::now(),
        }
    }

    pub async fn set_error(&self, msg: String) {
        let mut error = self.error_message.write().await;
        *error = Some(msg);
    }

    pub async fn get_error(&self) -> Option<String> {
        let error = self.error_message.read().await;
        error.clone()
    }

    pub async fn add_downloaded(&self, bytes: i64) {
        let mut downloaded = self.downloaded.write().await;
        *downloaded += bytes;
    }

    pub async fn get_downloaded(&self) -> i64 {
        let downloaded = self.downloaded.read().await;
        *downloaded
    }

    pub async fn snapshot(&self, current_speed: f64, average_speed: f64) -> DownloadSnapshot {
        let downloaded = self.get_downloaded().await;
        let error_message = self.get_error().await;

        let progress_percentage = if self.total_size > 0 {
            (downloaded as f64 / self.total_size as f64) * 100.0
        } else {
            0.0
        };

        let is_finished = downloaded >= self.total_size || error_message.is_some();

        DownloadSnapshot {
            downloaded,
            total_size: self.total_size,
            progress_percentage,
            is_finished,
            error_message,
            current_speed_bps: current_speed,
            average_speed_bps: average_speed,
            elapsed_seconds: self.start_time.elapsed().as_secs_f64(),
        }
    }
}

pub struct HTTPDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
    status: Option<DownloadStatus>,
}

/// Dynamic chunk worker - tracks real-time download progress for each chunk
/// progress and end_pos use AtomicI64, allowing main thread to read progress
/// and dynamically modify end_pos to split workload
struct ChunkWorker {
    /// Start offset of this chunk (fixed)
    start_pos: i64,
    /// Current download progress (atomically updated by download thread)
    progress: Arc<AtomicI64>,
    /// End offset of this chunk (can be dynamically reduced by main thread to reassign work)
    end_pos: Arc<AtomicI64>,
}

impl ChunkWorker {
    fn new(start: i64, end: i64) -> Self {
        ChunkWorker {
            start_pos: start,
            progress: Arc::new(AtomicI64::new(start)),
            end_pos: Arc::new(AtomicI64::new(end)),
        }
    }

    /// Remaining bytes not downloaded
    fn remaining(&self) -> i64 {
        let end = self.end_pos.load(Ordering::Relaxed);
        let progress = self.progress.load(Ordering::Relaxed);
        (end - progress).max(0)
    }
}

/// Minimum reassign size (2MB) - below this threshold no more splitting
const MIN_REASSIGN_SIZE: i64 = 2 * 1024 * 1024;
/// Maximum concurrent connections
const MAX_CONNECTIONS: usize = 64;
/// 单次下载最多允许的分块数量，防止异常大小/参数造成内存膨胀
const MAX_CHUNKS: usize = 16384;

fn stop_watcher(done: &Arc<AtomicBool>, handle: &tokio::task::JoinHandle<()>) {
    done.store(true, Ordering::Relaxed);
    handle.abort();
}

async fn flush_pending(
    downloaded_size: &Arc<RwLock<i64>>,
    monitor: &Arc<PerformanceMonitor>,
    local_downloaded: &mut i64,
) {
    if *local_downloaded > 0 {
        {
            let mut ds = downloaded_size.write().await;
            *ds += *local_downloaded;
        }
        monitor.add_bytes(*local_downloaded).await;
        *local_downloaded = 0;
    }
}

impl HTTPDownloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };

        HTTPDownloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
            status: None,
        }
    }

    async fn get_file_size(&self, task: &DownloadTask, token: &CancellationToken) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
        let config = self.base.config.as_ref().unwrap();
        let proxy = current_proxy(config).await;
        let client = get_client_for_config(config, proxy.as_deref()).await?;
        // HEAD 探测不得携带用户自定义 Range（会导致 Content-Length=0/206 或探测异常）
        let mut headers = build_request_headers(config, task, None).await?;
        headers.remove(RANGE);

        let mut head_status: Option<reqwest::StatusCode> = None;
        let config_arc = config.clone();
        match send_request_with_redirects(&client, http::Method::HEAD, &task.url, headers.clone(), token, &config_arc).await {
            Ok(response) => {
                if response.status().is_success() {
                    if let Some(len) = response
                        .headers()
                        .get(CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<i64>().ok())
                    {
                        if len >= 0 {
                            validate_file_size(len).map_err(|e| format!("Invalid remote file size: {}", e))?;
                            return Ok(len);
                        }
                    }
                } else {
                    head_status = Some(response.status());
                }
            }
            Err(e) => {
                if token.is_cancelled() {
                    return Err("cancelled".into());
                }
                eprintln!("HEAD request failed for {}: {}", task.url, e);
            }
        }

        if token.is_cancelled() {
            return Err("cancelled".into());
        }

        // HEAD 失败或缺少 Content-Length 时回退到 Range GET
        let mut range_headers = headers;
        range_headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));
        let response = send_request_with_redirects(
            &client,
            http::Method::GET,
            &task.url,
            range_headers,
            token,
            &config_arc,
        )
            .await
            .map_err(|e| format!("HEAD failed: {}, GET fallback failed: {}", head_status.map(|s| s.to_string()).unwrap_or_else(|| "no content-length".to_string()), e))?;

        let status = response.status();
        if status.as_u16() == 206 {
            if let Some(total) = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .and_then(|(_, _, total)| total)
            {
                if total > 0 {
                    validate_file_size(total).map_err(|e| format!("Invalid remote file size: {}", e))?;
                    return Ok(total);
                }
            }
        }
        if status.is_success() {
            if let Some(len) = response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<i64>().ok())
            {
                if len >= 0 {
                    validate_file_size(len).map_err(|e| format!("Invalid remote file size: {}", e))?;
                    return Ok(len);
                }
            }
        }

        if let Some(s) = head_status {
            return Err(format!("HEAD failed: {}", s).into());
        }
        Err(format!("GET fallback failed: {}", status).into())
    }

    async fn check_range_support(
        &self,
        task: &DownloadTask,
        headers: &HeaderMap,
        client: &Client,
        token: &CancellationToken,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let mut probe_headers = headers.clone();
        probe_headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));
        let config = self.base.config.as_ref().unwrap().clone();
        let response = send_request_with_redirects(
            client,
            http::Method::GET,
            &task.url,
            probe_headers,
            token,
            &config,
        )
        .await?;
        let status = response.status();
        if status.as_u16() == 206 {
            Ok(true)
        } else if status.is_success() {
            Ok(false)
        } else if status.as_u16() == 416 {
            // 空文件等场景下服务端会对 bytes=0-0 返回 416，回退为单连接全量下载
            Ok(false)
        } else {
            Err(format!("Range probe failed: {}", status).into())
        }
    }

    fn create_chunks_for_gaps(file_size: i64, chunk_size: i64, thread_count: usize, done: &[(i64, i64)]) -> Vec<DownloadChunk> {
        let min_chunks = thread_count.max(1).saturating_mul(2);
        let min_chunks_i64 = i64::try_from(min_chunks).unwrap_or(i64::MAX);
        let mut chunk_size = chunk_size.max(1);
        if file_size / min_chunks_i64 > chunk_size {
            chunk_size = file_size / min_chunks_i64;
            if chunk_size < 1024 * 1024 {
                chunk_size = 1024 * 1024;
            }
        }
        if chunk_size <= 0 {
            chunk_size = 1024 * 1024;
        }

        // 计算尚未完成的区间
        let mut gaps: Vec<(i64, i64)> = Vec::new();
        let mut cursor = 0i64;
        for (s, e) in done {
            let s = (*s).clamp(0, file_size);
            let e = (*e).clamp(-1, file_size - 1);
            if e < s {
                continue;
            }
            if s > cursor {
                gaps.push((cursor, s - 1));
            }
            if e + 1 > cursor {
                cursor = e + 1;
            }
        }
        if cursor < file_size {
            gaps.push((cursor, file_size - 1));
        }

        let mut chunks = Vec::new();
        'outer: for (gap_start, gap_end) in gaps {
            let mut offset = gap_start;
            while offset <= gap_end {
                let end = std::cmp::min(offset.saturating_add(chunk_size - 1), gap_end);
                chunks.push(DownloadChunk {
                    start_offset: offset,
                    end_offset: end,
                    done: false,
                });
                if chunks.len() > MAX_CHUNKS {
                    break 'outer;
                }
                offset = end + 1;
            }
        }

        chunks
    }

    /// Download a chunk (dynamic version)
    /// Reads worker's atomic end_pos so main thread can reduce our work range at any time
    async fn download_chunk_dynamic(
        &self,
        task: &DownloadTask,
        work_path: &str,
        start: i64,
        end_pos: Arc<AtomicI64>,
        progress: Arc<AtomicI64>,
        downloaded_size: Arc<RwLock<i64>>,
        token: CancellationToken,
        limiter: Arc<RateLimiter>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config = self.base.config.as_ref().unwrap().clone();
        let current_end = end_pos.load(Ordering::Relaxed);
        let proxy = current_proxy(&config).await;
        let client = get_client_for_config(&config, proxy.as_deref()).await?;
        let headers = build_request_headers(&config, task, Some((start, current_end))).await?;

        let response = send_request_with_redirects(
            &client,
            http::Method::GET,
            &task.url,
            headers,
            &token,
            &config,
        )
        .await?;

        let status = response.status();
        if status.as_u16() != 206 {
            return Err(format!("Range request failed: expected 206, got {}", status).into());
        }
        let content_range = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .ok_or("Missing Content-Range header in 206 response")?;
        let (cr_start, cr_end, total) = parse_content_range(content_range)
            .ok_or_else(|| format!("Invalid Content-Range header: {}", content_range))?;
        if cr_start != start {
            return Err(format!("Content-Range start mismatch: expected {}, got {}", start, cr_start).into());
        }
        if cr_end < cr_start {
            return Err(format!("Invalid Content-Range: {}", content_range).into());
        }
        if let Some(total) = total {
            if total <= 0 || total <= cr_end {
                return Err(format!("Invalid Content-Range total: {}", content_range).into());
            }
            validate_file_size(total).map_err(|e| format!("Invalid remote file size: {}", e))?;
        }

        let last_read = Arc::new(RwLock::new(Instant::now()));
        let throttling = Arc::new(AtomicBool::new(false));
        let (stall_tx, mut stall_rx) = mpsc::channel::<()>(1);
        let watcher_done = Arc::new(AtomicBool::new(false));
        let last_read_clone = last_read.clone();
        let watcher_done_clone = watcher_done.clone();
        let throttling_watcher = throttling.clone();
        let watcher = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                if watcher_done_clone.load(Ordering::Relaxed) {
                    break;
                }
                // 主动限速等待期间不算网络 stall
                if throttling_watcher.load(Ordering::Relaxed) {
                    continue;
                }
                let elapsed = {
                    let lr = last_read_clone.read().await;
                    lr.elapsed()
                };
                if elapsed > STALL_TIMEOUT {
                    let _ = stall_tx.send(()).await;
                    break;
                }
            }
        });

        let mut writer = match open_download_file_rw(work_path).await {
            Ok(w) => w,
            Err(e) => {
                stop_watcher(&watcher_done, &watcher);
                return Err(e);
            }
        };

        if let Err(e) = writer.seek(std::io::SeekFrom::Start(start as u64)).await {
            stop_watcher(&watcher_done, &watcher);
            return Err(e.into());
        }

        const BATCH_UPDATE_THRESHOLD: i64 = 512 * 1024;
        let mut local_downloaded = 0i64;
        let mut current_pos = start;
        let mut flush_tick = tokio::time::interval(Duration::from_millis(200));
        flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut stream = response.bytes_stream();

        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    stop_watcher(&watcher_done, &watcher);
                    flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
                    progress.store(current_pos, Ordering::Relaxed);
                    return Err("cancelled".into());
                }
                _ = stall_rx.recv() => {
                    stop_watcher(&watcher_done, &watcher);
                    flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
                    progress.store(current_pos, Ordering::Relaxed);
                    return Err("connection stalled".into());
                }
                _ = flush_tick.tick() => {
                    // 定时上报少量已下载数据，避免慢速下载长时间显示 0 进度
                    flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
                }
                item = stream.next() => {
                    let bytes = match item {
                        Some(Ok(bytes)) => bytes,
                        Some(Err(e)) => {
                            stop_watcher(&watcher_done, &watcher);
                            flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
                            progress.store(current_pos, Ordering::Relaxed);
                            return Err(e.into());
                        }
                        None => break,
                    };

                    {
                        let mut lr = last_read.write().await;
                        *lr = Instant::now();
                    }

                    let dynamic_end = end_pos.load(Ordering::Relaxed);
                    let bytes_len = bytes.len() as i64;

                    throttling.store(true, Ordering::Relaxed);
                    let throttle_res = tokio::select! {
                        _ = token.cancelled() => Err("cancelled"),
                        _ = limiter.throttle(&config, bytes_len as u64) => Ok(()),
                    };
                    throttling.store(false, Ordering::Relaxed);
                    if let Err(e) = throttle_res {
                        stop_watcher(&watcher_done, &watcher);
                        flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
                        progress.store(current_pos, Ordering::Relaxed);
                        return Err(e.into());
                    }
                    {
                        let mut lr = last_read.write().await;
                        *lr = Instant::now();
                    }

                    if current_pos + bytes_len > dynamic_end + 1 {
                        let usable = (dynamic_end + 1 - current_pos).max(0) as usize;
                        if usable > 0 {
                            if let Err(e) = writer.write_all(&bytes[..usable]).await {
                                stop_watcher(&watcher_done, &watcher);
                                return Err(e.into());
                            }
                            local_downloaded += usable as i64;
                            current_pos += usable as i64;
                            progress.store(current_pos, Ordering::Relaxed);
                        }
                        break;
                    }

                    if let Err(e) = writer.write_all(&bytes).await {
                        stop_watcher(&watcher_done, &watcher);
                        return Err(e.into());
                    }
                    local_downloaded += bytes_len;
                    current_pos += bytes_len;
                    progress.store(current_pos, Ordering::Relaxed);

                    if local_downloaded >= BATCH_UPDATE_THRESHOLD {
                        flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
                    }
                }
            }
        }

        stop_watcher(&watcher_done, &watcher);
        flush_pending(&downloaded_size, &self.monitor, &mut local_downloaded).await;
        progress.store(current_pos, Ordering::Relaxed);

        Ok(())
    }

    async fn download_single_stream(
        &self,
        task: &DownloadTask,
        file_size: i64,
        headers: HeaderMap,
        client: Client,
        token: CancellationToken,
        limiter: Arc<RateLimiter>,
        overwrite_policy: OverwritePolicy,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config = self.base.config.as_ref().unwrap().clone();
        let mut request_headers = headers;
        request_headers.remove(RANGE);

        let response = send_request_with_redirects(
            &client,
            http::Method::GET,
            &task.url,
            request_headers,
            &token,
            &config,
        )
        .await?;

        if !response.status().is_success() {
            return Err(format!("Bad status: {}", response.status()).into());
        }

        // 临时文件 + 原子 rename：失败/取消时不会留下半截目标文件或覆盖已有文件
        let mut staged = StagedFile::create(&task.save_path, Some(file_size), overwrite_policy).await?;
        let resume_state = { config.read().await.resume_state.clone() };
        if let Ok(mut rs) = resume_state.lock() {
            rs.remove(&task.save_path);
        }

        let last_read = Arc::new(RwLock::new(Instant::now()));
        let throttling = Arc::new(AtomicBool::new(false));
        let (stall_tx, mut stall_rx) = mpsc::channel::<()>(1);
        let watcher_done = Arc::new(AtomicBool::new(false));
        let last_read_clone = last_read.clone();
        let watcher_done_clone = watcher_done.clone();
        let throttling_watcher = throttling.clone();
        let watcher = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                if watcher_done_clone.load(Ordering::Relaxed) {
                    break;
                }
                if throttling_watcher.load(Ordering::Relaxed) {
                    continue;
                }
                let elapsed = {
                    let lr = last_read_clone.read().await;
                    lr.elapsed()
                };
                if elapsed > STALL_TIMEOUT {
                    let _ = stall_tx.send(()).await;
                    break;
                }
            }
        });

        let mut downloaded: i64 = 0;
        let mut stream = response.bytes_stream();

        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    stop_watcher(&watcher_done, &watcher);
                    return Err("cancelled".into());
                }
                _ = stall_rx.recv() => {
                    stop_watcher(&watcher_done, &watcher);
                    return Err("connection stalled".into());
                }
                item = stream.next() => {
                    let bytes = match item {
                        Some(Ok(bytes)) => bytes,
                        Some(Err(e)) => {
                            stop_watcher(&watcher_done, &watcher);
                            return Err(e.into());
                        }
                        None => break,
                    };

                    {
                        let mut lr = last_read.write().await;
                        *lr = Instant::now();
                    }

                    throttling.store(true, Ordering::Relaxed);
                    let throttle_res = tokio::select! {
                        _ = token.cancelled() => Err("cancelled"),
                        _ = limiter.throttle(&config, bytes.len() as u64) => Ok(()),
                    };
                    throttling.store(false, Ordering::Relaxed);
                    if let Err(e) = throttle_res {
                        stop_watcher(&watcher_done, &watcher);
                        return Err(e.into());
                    }
                    {
                        let mut lr = last_read.write().await;
                        *lr = Instant::now();
                    }

                    let bytes_len = bytes.len() as i64;
                    if downloaded.saturating_add(bytes_len) > file_size {
                        stop_watcher(&watcher_done, &watcher);
                        return Err(format!(
                            "response exceeded expected size: {}/{} bytes",
                            downloaded.saturating_add(bytes_len),
                            file_size
                        ).into());
                    }
                    if let Err(e) = staged.file_mut().write_all(&bytes).await {
                        stop_watcher(&watcher_done, &watcher);
                        return Err(e.into());
                    }
                    downloaded += bytes_len;
                    self.monitor.add_bytes(bytes_len).await;
                }
            }
        }

        stop_watcher(&watcher_done, &watcher);

        if downloaded != file_size {
            return Err(format!("download incomplete: {}/{} bytes", downloaded, file_size).into());
        }

        staged.commit(overwrite_policy).await?;
        Ok(())
    }

    fn spawn_chunk_task(
        &self,
        join_set: &mut tokio::task::JoinSet<(Arc<ChunkWorker>, Result<(), Box<dyn std::error::Error + Send + Sync>>)>,
        task: &DownloadTask,
        work_path: &str,
        worker: &Arc<ChunkWorker>,
        downloaded_size: Arc<RwLock<i64>>,
        token: CancellationToken,
        limiter: Arc<RateLimiter>,
    ) {
        let self_clone = self.clone_downloader();
        let task_clone = task.clone();
        let work_path = work_path.to_string();
        let start = worker.start_pos;
        let end_pos = worker.end_pos.clone();
        let progress = worker.progress.clone();
        let worker_ref = worker.clone();

        join_set.spawn(async move {
            let result = self_clone
                .download_chunk_dynamic(
                    &task_clone,
                    &work_path,
                    start,
                    end_pos,
                    progress,
                    downloaded_size,
                    token,
                    limiter,
                )
                .await;
            (worker_ref, result)
        });
    }

    fn collect_ranges(existing: &[(i64, i64)], workers: &[Arc<ChunkWorker>], file_size: i64) -> Vec<(i64, i64)> {
        let mut ranges = existing.to_vec();
        for w in workers {
            let p = w.progress.load(Ordering::Relaxed);
            if p > w.start_pos {
                let end = (p - 1).min(file_size - 1);
                if end >= w.start_pos {
                    ranges.push((w.start_pos, end));
                }
            }
        }
        merge_ranges(ranges)
    }
}

impl Default for BaseDownloader {
    fn default() -> Self {
        BaseDownloader {
            total_size: 0,
            downloaded: 0,
            last_downloaded: 0,
            start_time: Instant::now(),
            chunks: Vec::new(),
            ws_client: None,
            socket_client: None,
            config: None,
            running: true,
        }
    }
}

#[async_trait::async_trait]
impl Downloader for HTTPDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config = self.base.config.as_ref().unwrap().clone();
        validate_save_path(&task.save_path)?;
        let parsed_url = validate_http_url(&task.url)?;
        let policy = config.read().await.host_policy.clone();
        policy.validate_url(&parsed_url).await?;
        let overwrite_policy = config.read().await.overwrite_policy;
        // 在发起请求前拒绝 symlink 目标、目录目标以及 FailIfExists 下的已有目标
        check_target_for_write(&task.save_path, overwrite_policy)?;
        let token = config
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(CancellationToken::new);
        if token.is_cancelled() {
            return Err("cancelled".into());
        }
        let (thread_count, chunk_size_mb) = {
            let cfg = config.read().await;
            (cfg.thread_count.max(1), cfg.chunk_size_mb.max(1))
        };

        let file_size = self.get_file_size(task, &token).await?;
        validate_file_size(file_size)?;

        self.status = Some(DownloadStatus::new(file_size));
        self.monitor.set_total_bytes(file_size);

        let proxy = current_proxy(&config).await;
        let client = get_client_for_config(&config, proxy.as_deref()).await?;
        let headers = build_request_headers(&config, task, None).await?;

        let supports_range = self.check_range_support(task, &headers, &client, &token).await?;
        if !supports_range {
            eprintln!("Server does not support Range for {}, falling back to single connection download", task.url);
            let before = self.monitor.total_bytes_snapshot();
            let result = self
                .download_single_stream(task, file_size, headers, client, token, Arc::new(RateLimiter::new()), overwrite_policy)
                .await;
            if result.is_err() {
                // 单流本次尝试失败后重试会重新下载全部数据，回滚本次已统计字节避免 total_bytes 超出总大小
                let after = self.monitor.total_bytes_snapshot();
                self.monitor.subtract_bytes(after - before);
            }
            return result;
        }

        let resume_state = { config.read().await.resume_state.clone() };
        let active_staging = { config.read().await.active_staging.clone() };
        let mut existing_ranges: Vec<(i64, i64)> = {
            let rs = resume_state.lock().unwrap_or_else(|e| e.into_inner());
            rs.get(&task.save_path).cloned().unwrap_or_default()
        };
        // 复用暂停/失败时保留的随机 staging 临时文件（断点续传/重试）
        let prev_staging = {
            let map = active_staging.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&task.save_path).cloned()
        };
        let staged = if let Some(prev) = prev_staging.filter(|p| p.exists()) {
            if existing_ranges.is_empty() {
                let _ = std::fs::remove_file(&prev);
                StagedFile::create(&task.save_path, Some(file_size), overwrite_policy).await?
            } else {
                existing_ranges = merge_ranges(existing_ranges);
                StagedFile::from_existing(prev, &task.save_path)?
            }
        } else {
            existing_ranges.clear();
            StagedFile::create(&task.save_path, Some(file_size), overwrite_policy).await?
        };

        let chunk_size = i64::try_from(chunk_size_mb.saturating_mul(1024 * 1024)).unwrap_or(i64::MAX);
        let chunks = Self::create_chunks_for_gaps(file_size, chunk_size, thread_count, &existing_ranges);
        if chunks.len() > MAX_CHUNKS {
            if let Ok(mut map) = active_staging.lock() {
                map.remove(&task.save_path);
            }
            return Err(format!("Too many chunks ({}), refusing to allocate", chunks.len()).into());
        }

        if chunks.is_empty() {
            // 全部区间已完成（例如 0 字节或续传已覆盖全部数据）：直接原子提交
            if let Ok(mut rs) = resume_state.lock() {
                rs.remove(&task.save_path);
            }
            if let Ok(mut map) = active_staging.lock() {
                map.remove(&task.save_path);
            }
            staged.commit(overwrite_policy).await?;
            return Ok(());
        }

        let work_path = staged.temp_path().to_string_lossy().to_string();
        let limiter = Arc::new(RateLimiter::new());
        let downloaded_size = Arc::new(RwLock::new(0i64));
        let mut all_workers: Vec<Arc<ChunkWorker>> = Vec::new();
        let mut join_set = tokio::task::JoinSet::new();

        for chunk in chunks {
            let worker = Arc::new(ChunkWorker::new(chunk.start_offset, chunk.end_offset));
            all_workers.push(worker.clone());
            self.spawn_chunk_task(&mut join_set, task, &work_path, &worker, downloaded_size.clone(), token.clone(), limiter.clone());
        }
        let mut active_count = all_workers.len();

        let mut first_error: Option<Box<dyn std::error::Error + Send + Sync>> = None;
        let mut cancelled = false;

        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    cancelled = true;
                    break;
                }
                res = join_set.join_next() => {
                    match res {
                        None => break,
                        Some(Ok((worker, Ok(())))) => {
                            active_count = active_count.saturating_sub(1);
                            // 若 worker 提前结束（响应体短于请求范围），把剩余量清零避免重复切分
                            let p = worker.progress.load(Ordering::Relaxed);
                            let e = worker.end_pos.load(Ordering::Relaxed);
                            if p <= e {
                                worker.end_pos.store(p - 1, Ordering::Relaxed);
                            }

                            if active_count < MAX_CONNECTIONS {
                                let mut max_remaining = 0i64;
                                let mut max_worker: Option<&Arc<ChunkWorker>> = None;
                                for w in &all_workers {
                                    let remaining = w.remaining();
                                    if remaining > max_remaining {
                                        max_remaining = remaining;
                                        max_worker = Some(w);
                                    }
                                }

                                if max_remaining > MIN_REASSIGN_SIZE {
                                    if let Some(w) = max_worker {
                                        let current_progress = w.progress.load(Ordering::Relaxed);
                                        let current_end = w.end_pos.load(Ordering::Relaxed);
                                        let remaining = current_end - current_progress;
                                        if remaining > MIN_REASSIGN_SIZE {
                                            let mid = current_progress + remaining / 2;
                                            w.end_pos.store(mid, Ordering::Relaxed);

                                            let new_worker = Arc::new(ChunkWorker::new(mid + 1, current_end));
                                            all_workers.push(new_worker.clone());
                                            self.spawn_chunk_task(&mut join_set, task, &work_path, &new_worker, downloaded_size.clone(), token.clone(), limiter.clone());
                                            active_count += 1;

                                            eprintln!("Dynamic split: [{} - {}] split to [{} - {}], active connections: {}",
                                                current_progress, mid, mid + 1, current_end, active_count);
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok((_worker, Err(e)))) => {
                            if token.is_cancelled() || e.to_string() == "cancelled" {
                                cancelled = true;
                            } else {
                                first_error = Some(e);
                            }
                            break;
                        }
                        Some(Err(e)) => {
                            if token.is_cancelled() || e.is_cancelled() {
                                cancelled = true;
                            } else {
                                first_error = Some(format!("worker panic: {}", e).into());
                            }
                            break;
                        }
                    }
                }
            }
        }

        if cancelled || first_error.is_some() {
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}

            let merged = Self::collect_ranges(&existing_ranges, &all_workers, file_size);
            if let Ok(mut rs) = resume_state.lock() {
                rs.insert(task.save_path.clone(), merged);
            }
            // 保留随机 staging 临时文件与路径映射，供 pause/resume 或 retry 继续使用
            let kept = staged.persist().await?;
            if let Ok(mut map) = active_staging.lock() {
                map.insert(task.save_path.clone(), kept);
            }

            if cancelled {
                return Err("cancelled".into());
            }
            return Err(first_error.unwrap());
        }

        let merged = Self::collect_ranges(&existing_ranges, &all_workers, file_size);
        let covered: i64 = merged.iter().map(|(s, e)| e - s + 1).sum();
        if covered < file_size {
            if let Ok(mut rs) = resume_state.lock() {
                rs.insert(task.save_path.clone(), merged);
            }
            let kept = staged.persist().await?;
            if let Ok(mut map) = active_staging.lock() {
                map.insert(task.save_path.clone(), kept);
            }
            return Err(format!("download incomplete: {}/{} bytes", covered, file_size).into());
        }

        if let Ok(mut rs) = resume_state.lock() {
            rs.remove(&task.save_path);
        }
        if let Ok(mut map) = active_staging.lock() {
            map.remove(&task.save_path);
        }
        staged.commit(overwrite_policy).await?;

        Ok(())
    }

    fn get_type(&self) -> String {
        "http".to_string()
    }

    async fn cancel(&mut self, _downloader: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> {
        if let Some(ref status) = self.status {
            let stats = self.monitor.get_stats().await;
            let current_speed = stats.get("current_speed_bps").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let average_speed = stats.get("average_speed_bps").and_then(|v| v.as_f64()).unwrap_or(0.0);

            let snapshot = status.snapshot(current_speed, average_speed).await;
            Some(Box::new(snapshot))
        } else {
            None
        }
    }
}

impl HTTPDownloader {
    fn clone_downloader(&self) -> Self {
        HTTPDownloader {
            base: BaseDownloader {
                config: self.base.config.clone(),
                running: self.base.running,
                ..Default::default()
            },
            monitor: self.monitor.clone(),
            status: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn test_policy_aware_resolver_blocks_private_dns() {
        // localhost 正常情况下解析到环回地址，应在建连解析阶段被拒绝（消除 DNS rebinding 窗口）
        let blocked = resolve_with_policy("localhost".to_string(), true).await;
        assert!(blocked.is_err(), "block_private 应拒绝解析到环回地址的主机名");
        let allowed = resolve_with_policy("localhost".to_string(), false).await;
        assert!(allowed.is_ok(), "未启用封禁时应正常解析");
        // 公网 IP 字面量在封禁模式下仍可解析（validate_host 已在请求前拦截私网字面量）
        let public_ip = resolve_with_policy("93.184.216.34".to_string(), true).await;
        assert!(public_ip.is_ok());
    }

    #[tokio::test]
    async fn test_proxy_with_block_private_is_rejected() {
        let err = get_client_with_policy(Some("http://127.0.0.1:8080"), true).await;
        assert!(err.is_err(), "block_private 与代理组合应被拒绝以避免绕过 DNS rebinding 防护");
        let ok = get_client_with_policy(Some("http://127.0.0.1:8080"), false).await;
        assert!(ok.is_ok());
    }

    #[test]
    fn test_parse_content_range() {
        assert_eq!(parse_content_range("bytes 0-0/5242880"), Some((0, 0, Some(5242880))));
        assert_eq!(parse_content_range("bytes 100-199/*"), Some((100, 199, None)));
        assert_eq!(parse_content_range("invalid"), None);
    }

    #[test]
    fn test_create_chunks_for_gaps_resume() {
        let done = vec![(0, 1023)];
        let chunks = HTTPDownloader::create_chunks_for_gaps(2048, 1024, 1, &done);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start_offset, 1024);
        assert_eq!(chunks[0].end_offset, 2047);
    }

    #[test]
    fn test_create_chunks_zero_threads_no_panic() {
        let chunks = HTTPDownloader::create_chunks_for_gaps(2048, 1024, 0, &[]);
        assert!(!chunks.is_empty());
        assert_eq!(chunks[0].start_offset, 0);
    }

    #[test]
    fn test_create_chunks_for_large_file_over_4gb() {
        let file_size = 5 * 1024 * 1024 * 1024i64;
        let chunks = HTTPDownloader::create_chunks_for_gaps(file_size, 10 * 1024 * 1024, 4, &[]);
        assert!(!chunks.is_empty());
        let covered: i64 = chunks.iter().map(|c| c.end_offset - c.start_offset + 1).sum();
        assert_eq!(covered, file_size, "大文件分块应完整覆盖且无溢出");
        assert_eq!(chunks[0].start_offset, 0);
        assert_eq!(chunks.last().unwrap().end_offset, file_size - 1);
    }

    #[test]
    fn test_merge_ranges() {
        let merged = merge_ranges(vec![(0, 9), (10, 19), (30, 39), (35, 45)]);
        assert_eq!(merged, vec![(0, 19), (30, 45)]);
    }

    #[test]
    fn test_validate_proxy_url() {
        assert_eq!(validate_proxy_url(" http://127.0.0.1:8080 ").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(validate_proxy_url("https://proxy.example.com:8443").unwrap(), "https://proxy.example.com:8443");
        assert_eq!(validate_proxy_url("").unwrap(), "");
        assert!(validate_proxy_url("file:///etc/passwd").is_err());
        assert!(validate_proxy_url("ftp://proxy.example.com:21").is_err());
        assert!(validate_proxy_url("http://").is_err());
        assert!(validate_proxy_url("http://127.0.0.1:0").is_err());
        assert!(validate_proxy_url("http://127.0.0.1:8080\r\nX: y").is_err());
    }

    #[test]
    fn test_validate_http_url() {
        assert_eq!(validate_http_url("http://example.com/a.bin").unwrap().scheme(), "http");
        assert_eq!(validate_http_url("https://example.com/a.bin").unwrap().scheme(), "https");
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("gopher://example.com/x").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());
        assert!(validate_http_url("").is_err());
        assert!(validate_http_url("http://").is_err());
    }

    #[test]
    fn test_redirect_origin_and_safe_headers() {
        let a = url::Url::parse("https://example.com/a").unwrap();
        let b = url::Url::parse("https://example.com/b").unwrap();
        let c = url::Url::parse("https://cdn.example.com/b").unwrap();
        let d = url::Url::parse("https://example.com:8443/b").unwrap();
        assert!(same_origin(&a, &b));
        assert!(!same_origin(&a, &c));
        assert!(!same_origin(&a, &d));

        assert!(is_safe_redirect_header(&USER_AGENT));
        assert!(is_safe_redirect_header(&ACCEPT));
        assert!(is_safe_redirect_header(&RANGE));
        assert!(!is_safe_redirect_header(&reqwest::header::AUTHORIZATION));
        assert!(!is_safe_redirect_header(&reqwest::header::COOKIE));
        assert!("x-token".parse::<reqwest::header::HeaderName>().map(|n| !is_safe_redirect_header(&n)).unwrap());
    }

    #[tokio::test]
    async fn test_custom_headers_cannot_override_range() {
        let task = DownloadTask {
            url: "http://example.com/a.bin".to_string(),
            save_path: "/tmp/a.bin".to_string(),
            show_name: "a".to_string(),
            id: "1".to_string(),
            headers: HashMap::from([("Range".to_string(), "bytes=0-1".to_string())]),
        };
        let config = DownloadConfig::new(
            vec![task.clone()],
            1,
            1,
            None,
            false,
            None,
            None,
            UA.to_string(),
            HashMap::from([("range".to_string(), "bytes=0-99".to_string())]),
        );
        let config = Arc::new(RwLock::new(config));
        let headers = build_request_headers(&config, &task, Some((10, 20))).await.unwrap();
        assert_eq!(headers.get(RANGE).unwrap().to_str().unwrap(), "bytes=10-20");
    }
}
