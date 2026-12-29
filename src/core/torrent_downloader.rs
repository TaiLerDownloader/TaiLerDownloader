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
        if !task.url.starts_with("magnet:") {
            if let Ok(parsed_url) = url::Url::parse(&task.url) {
                let host_policy = config_ref.read().await.host_policy.clone();
                host_policy.validate_url(&parsed_url).await?;
            }
        }
        if token.is_cancelled() {
            return Err("cancelled".into());
        }

        // Build AddTorrent parameters
        let add_torrent = if task.url.starts_with("magnet:") {
            AddTorrent::from_url(&task.url)
        } else if task.url.ends_with(".torrent") {
            super::http_downloader::validate_http_url(&task.url)?;
            // .torrent file URL - first download file content
            AddTorrent::from_url(&task.url)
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

            // Check if completed
            if downloaded >= total && total > 0 {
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
