#![cfg(feature = "torrent")]

use std::sync::Arc;
use std::time::Duration;
use std::path::PathBuf;
use tokio::sync::RwLock;

use librqbit::{AddTorrent, AddTorrentOptions, Session, SessionOptions};

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{validate_file_size, validate_save_path};

/// BitTorrent Downloader
/// Supports magnet: links, torrent file URLs, DHT network, PEX (Peer Exchange)
/// Based on librqbit - Rust BitTorrent client library
pub struct TorrentDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

const MAX_TORRENT_METADATA_BYTES: usize = 16 * 1024 * 1024;

/// 校验 magnet 链接中的 tracker 主机是否满足 HostPolicy
fn validate_magnet_trackers(policy: &super::downloader::HostPolicy, magnet: &str) -> Result<(), String> {
    let parsed = url::Url::parse(magnet).map_err(|e| format!("Invalid magnet URL: {}", e))?;
    for (key, value) in parsed.query_pairs() {
        if key != "tr" {
            continue;
        }
        let tracker = value.trim();
        if tracker.is_empty() {
            continue;
        }
        let parsed_tracker = url::Url::parse(tracker)
            .map_err(|e| format!("Invalid tracker URL '{}': {}", tracker, e))?;
        match parsed_tracker.scheme() {
            "http" | "https" | "udp" | "ws" | "wss" => {}
            other => return Err(format!("Unsupported tracker scheme '{}'", other)),
        }
        let host = parsed_tracker
            .host_str()
            .ok_or_else(|| format!("Tracker URL missing host: {}", tracker))?;
        policy.validate_host(host)?;
    }
    Ok(())
}

impl TorrentDownloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };

        TorrentDownloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
        }
    }

    async fn download_with_session(
        &mut self,
        session: &Arc<Session>,
        task: &DownloadTask,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config_ref = self.base.config.as_ref().unwrap().clone();
        let token = config_ref
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        let host_policy = config_ref.read().await.host_policy.clone();
        if task.url.starts_with("magnet:") {
            validate_magnet_trackers(&host_policy, &task.url)?;
        } else {
            let parsed_url = url::Url::parse(&task.url)
                .map_err(|e| format!("Invalid torrent URL: {}", e))?;
            host_policy.validate_url(&parsed_url).await?;
        }
        if token.is_cancelled() {
            return Err("cancelled".into());
        }

        // Build AddTorrent parameters：
        // 1) .torrent 元数据由本库 HTTP 客户端抓取（走 HostPolicy + 代理 + 重定向校验），
        //    不再交给 librqbit 内部 client 绕过策略；
        // 2) magnet 链接在默认策略下使用 librqbit 解析。
        let add_torrent = if task.url.starts_with("magnet:") {
            AddTorrent::from_url(&task.url)
        } else if task.url.to_ascii_lowercase().split('?').next().unwrap_or("").ends_with(".torrent") {
            let parsed_url = super::http_downloader::validate_http_url(&task.url)?;
            let proxy = config_ref.read().await.proxy_url.clone();
            let client = super::http_downloader::get_client_for_config(&config_ref, proxy.as_deref()).await?;
            let headers = super::http_downloader::build_request_headers(&config_ref, task, None).await?;
            let response = tokio::select! {
                _ = token.cancelled() => return Err("cancelled".into()),
                res = tokio::time::timeout(
                    Duration::from_secs(30),
                    super::http_downloader::send_request_with_redirects(
                        &client,
                        http::Method::GET,
                        parsed_url.as_str(),
                        headers,
                        &token,
                        &config_ref,
                    ),
                ) => match res {
                    Ok(Ok(resp)) => resp,
                    Ok(Err(e)) => return Err(format!("Failed to fetch .torrent metadata: {}", e).into()),
                    Err(_) => return Err("Timed out fetching .torrent metadata".into()),
                }
            };
            if !response.status().is_success() {
                return Err(format!("Failed to fetch .torrent metadata: HTTP {}", response.status()).into());
            }
            let mut bytes: Vec<u8> = Vec::new();
            let mut stream = response.bytes_stream();
            use futures::StreamExt;
            loop {
                let chunk = tokio::select! {
                    _ = token.cancelled() => return Err("cancelled".into()),
                    res = tokio::time::timeout(Duration::from_secs(30), stream.next()) => match res {
                        Ok(item) => item,
                        Err(_) => return Err("Timed out reading .torrent metadata".into()),
                    }
                };
                match chunk {
                    Some(Ok(data)) => {
                        if bytes.len().saturating_add(data.len()) > MAX_TORRENT_METADATA_BYTES {
                            return Err("Torrent metadata too large".into());
                        }
                        bytes.extend_from_slice(&data);
                    }
                    Some(Err(e)) => return Err(format!("Failed to read .torrent metadata: {}", e).into()),
                    None => break,
                }
            }
            AddTorrent::from_bytes(bytes::Bytes::from(bytes))
        } else {
            return Err(format!("Unsupported BT URL format: {}", task.url).into());
        };

        // Add torrent and start download
        let opts = AddTorrentOptions {
            ..Default::default()
        };

        let response = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(
                Duration::from_secs(120),
                session.add_torrent(add_torrent, Some(opts)),
            ) => match res {
                Ok(Ok(response)) => response,
                Ok(Err(e)) => return Err(format!("Failed to add torrent: {}", e).into()),
                Err(_) => return Err("Timed out adding torrent".into()),
            }
        };

        let handle = match response {
            librqbit::AddTorrentResponse::Added(_, handle) => handle,
            librqbit::AddTorrentResponse::AlreadyManaged(_, handle) => {
                eprintln!("BT torrent already exists, continuing download");
                handle
            }
            librqbit::AddTorrentResponse::ListOnly(_info) => {
                eprintln!("BT torrent added in list-only mode");
                return Err("Torrent added in list-only mode, download not started".into());
            }
        };

        eprintln!("BT download started, waiting for completion...");

        // Poll for download completion
        let mut last_reported_bytes: u64 = 0;
        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    eprintln!("BT download cancelled by user");
                    return Err("cancelled".into());
                }
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }

            let stats = handle.stats();
            if let Some(err) = stats.error.as_deref() {
                return Err(format!("Torrent error: {}", err).into());
            }
            let downloaded = stats.progress_bytes;
            let total = stats.total_bytes;

            if total > 0 {
                let total_i64 = i64::try_from(total)
                    .map_err(|_| format!("Torrent size too large: {}", total))?;
                validate_file_size(total_i64)
                    .map_err(|e| format!("Invalid torrent size: {}", e))?;
            }

            // Update progress
            let new_bytes = downloaded.saturating_sub(last_reported_bytes);
            if new_bytes > 0 {
                if last_reported_bytes == 0 {
                    self.monitor.set_total_bytes(total as i64);
                }
                self.monitor.add_bytes(new_bytes as i64).await;
                last_reported_bytes = downloaded;
            }

            // Check if completed（total==0 时不能只靠 total 判断，需检查 finished 状态避免死循环）
            if stats.finished || (total > 0 && downloaded >= total) {
                eprintln!("BT download complete: {:.2} MB", total as f64 / 1024.0 / 1024.0);
                break;
            }

            // Check if cancelled
            if !self.base.running || token.is_cancelled() {
                eprintln!("BT download cancelled by user");
                return Err("cancelled".into());
            }
        }

        Ok(())
    }
}

#[async_trait::async_trait]
impl Downloader for TorrentDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        validate_save_path(&task.save_path)?;
        {
            let cfg = self.base.config.as_ref().unwrap().read().await;
            let policy = &cfg.host_policy;
            let proxy_configured = cfg.proxy_url.as_deref().map(|p| !p.trim().is_empty()).unwrap_or(false);
            // BitTorrent Peer/DHT/UDP 连接无法由客户端 HostPolicy/HTTP 代理约束：
            // 在启用白名单、私网封禁或代理时 fail-closed，避免策略被协议绕过。
            if policy.block_private || !policy.allowlist.is_empty() || proxy_configured {
                return Err(
                    "BitTorrent peer connections cannot be constrained by HostPolicy or HTTP proxy; \
                     disable block_private/allowlist/proxy or use another protocol"
                        .into(),
                );
            }
        }

        // Determine output directory (get parent from save_path)
        let save_path = PathBuf::from(&task.save_path);
        let output_dir = save_path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."))
            .to_path_buf();

        eprintln!("BT download: {} -> {:?}", task.url, output_dir);

        // 显式禁用本地监听/uTP：当前只使用 TCP 连接，同时规避 librqbit-utp
        // 依赖 ringbuf 0.4.8 中未被触发的 Consumer::skip/clear 告警路径（见安全报告）。
        let session_opts = SessionOptions {
            listen: None,
            ..Default::default()
        };
        // Create librqbit Session
        let session = Session::new_with_opts(output_dir, session_opts).await
            .map_err(|e| format!("Failed to create BT Session: {}", e))?;

        let result = self.download_with_session(&session, task).await;

        // 无论成功、失败或取消都停止后台 torrent 任务，避免连接与写入泄漏
        session.stop().await;
        result
    }

    fn get_type(&self) -> String {
        "BitTorrent".to_string()
    }

    async fn cancel(&mut self, _downloader: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

impl Default for TorrentDownloader {
    fn default() -> Self {
        TorrentDownloader {
            base: BaseDownloader::new(),
            monitor: Arc::new(PerformanceMonitor::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::downloader::HostPolicy;

    #[test]
    fn test_magnet_trackers_enforce_host_policy() {
        let policy = HostPolicy::from_allowlist(vec!["tracker.example.com".to_string()]).unwrap();
        let ok = "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&tr=http%3A%2F%2Ftracker.example.com%2Fannounce";
        assert!(validate_magnet_trackers(&policy, ok).is_ok());
        let bad = "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&tr=http%3A%2F%2Fevil.example.net%2Fannounce";
        assert!(validate_magnet_trackers(&policy, bad).is_err());
    }

    #[tokio::test]
    async fn test_torrent_rejects_restrictive_host_policy() {
        let task = DownloadTask {
            url: "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01".to_string(),
            save_path: "/tmp/tld_torrent_policy.bin".to_string(),
            show_name: "t".to_string(),
            id: "1".to_string(),
            headers: std::collections::HashMap::new(),
        };
        let mut cfg = DownloadConfig::new(
            vec![task.clone()], 1, 1, None, false, None, None, "ua".to_string(), std::collections::HashMap::new(),
        );
        cfg.host_policy = HostPolicy { allowlist: vec![], block_private: true };
        let config = Arc::new(RwLock::new(cfg));
        let mut d = TorrentDownloader::new(config).await;
        let err = d.download(&task).await.unwrap_err().to_string();
        assert!(err.contains("cannot be constrained"), "{}", err);
    }
}
