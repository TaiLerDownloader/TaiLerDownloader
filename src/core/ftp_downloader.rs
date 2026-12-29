#![cfg(feature = "ftp")]

use std::sync::Arc;
use std::time::{Duration, Instant};
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use tokio::sync::RwLock;

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{check_target_for_write, validate_file_size, validate_save_path, StagedSyncFile};
#[allow(unused_imports)]
use suppaftp::FtpStream;
#[allow(unused_imports)]
use suppaftp::types::FileType;

/// FTP Downloader
/// Uses suppaftp synchronous API + tokio::task::spawn_blocking
/// suppaftp async tokio API has complex generic inference issues, synchronous API is more stable
pub struct FTPDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

impl FTPDownloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };

        FTPDownloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
        }
    }

    /// Parse FTP URL (host:port, path, username, password)
    fn parse_ftp_url(url: &str) -> Result<(String, String, String, String), Box<dyn std::error::Error + Send + Sync>> {
        let parsed = url::Url::parse(url)
            .map_err(|e| format!("Invalid FTP URL: {}", e))?;

        // 当前构建未启用 FTP over TLS，拒绝 ftps:// 以避免把凭据明文发送到网络中
        match parsed.scheme() {
            "ftp" => {}
            "ftps" => {
                return Err("FTPS is not supported in this build; refusing to send credentials over plaintext FTP".into())
            }
            other => return Err(format!("Invalid FTP URL scheme '{}'", other).into()),
        }

        let host = parsed.host_str()
            .ok_or("FTP URL missing host")?;
        if host.is_empty() {
            return Err("FTP URL missing host".into());
        }
        let port = parsed.port().unwrap_or(21);
        if port == 0 {
            return Err("Invalid FTP port".into());
        }
        let host_owned = host.to_string();
        let path = parsed.path().to_string();
        let username = if parsed.username().is_empty() {
            "anonymous".to_string()
        } else {
            parsed.username().to_string()
        };
        let password = parsed.password().unwrap_or("anonymous@").to_string();

        Ok((format!("{}:{}", host_owned, port), path, username, password))
    }

    fn resolve_addr(addr: &str) -> Result<SocketAddr, String> {
        addr.to_socket_addrs()
            .map_err(|e| format!("FTP address resolution failed ({}): {}", addr, e))?
            .next()
            .ok_or_else(|| format!("FTP address resolution failed ({}): no address", addr))
    }
}

#[async_trait::async_trait]
impl Downloader for FTPDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (addr, path, username, password) = Self::parse_ftp_url(&task.url)?;
        let save_path = task.save_path.clone();
        validate_save_path(&save_path)?;
        let monitor = self.monitor.clone();
        let config = self.base.config.as_ref().unwrap().clone();
        let parsed_url = url::Url::parse(&task.url).map_err(|e| format!("Invalid FTP URL: {}", e))?;
        let host_policy = config.read().await.host_policy.clone();
        host_policy.validate_url(&parsed_url).await?;
        let block_private = host_policy.block_private;
        let token = config
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        let overwrite_policy = config.read().await.overwrite_policy;
        check_target_for_write(&save_path, overwrite_policy)?;

        eprintln!("FTP connecting: {} (user: {})", addr, username);

        // Execute synchronous FTP operations in blocking thread
        let token_for_block = token.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<(i64, f64), String> {
            use suppaftp::FtpStream;

            let socket_addr = Self::resolve_addr(&addr)?;
            if block_private && super::downloader::HostPolicy::is_private_ip(socket_addr.ip()) {
                return Err(format!(
                    "FTP host resolves to private IP {} (blocked by host policy)",
                    socket_addr.ip()
                ));
            }
            let stream = std::net::TcpStream::connect_timeout(&socket_addr, Duration::from_secs(15))
                .map_err(|e| format!("FTP connection failed: {}", e))?;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
            let mut ftp = FtpStream::connect_with_stream(stream)
                .map_err(|e| format!("FTP connection failed: {}", e))?;
            ftp = ftp.passive_stream_builder(move |data_addr| {
                // 防止 FTP PASV 响应把数据连接重定向到私网地址（FTP bounce / SSRF）
                if block_private && super::downloader::HostPolicy::is_private_ip(data_addr.ip()) {
                    return Err(suppaftp::FtpError::ConnectionError(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("FTP data address {} is private (blocked by host policy)", data_addr),
                    )));
                }
                let stream = std::net::TcpStream::connect_timeout(&data_addr, Duration::from_secs(15))
                    .map_err(suppaftp::FtpError::ConnectionError)?;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                Ok(stream)
            });

            // Login
            ftp.login(&username, &password)
                .map_err(|e| format!("FTP login failed: {}", e))?;

            // Set binary transfer mode
            ftp.transfer_type(FileType::Binary)
                .map_err(|e| format!("Failed to set binary mode: {}", e))?;

            // Get file size
            let file_size_usize = ftp.size(&path)
                .map_err(|e| format!("Failed to get file size: {}", e))?;
            let file_size = i64::try_from(file_size_usize)
                .map_err(|_| format!("FTP file size too large: {}", file_size_usize))?;
            validate_file_size(file_size)
                .map_err(|e| format!("Invalid FTP file size: {}", e))?;

            eprintln!("FTP file size: {} bytes ({:.2} MB)",
                file_size, file_size as f64 / 1024.0 / 1024.0);

            // 临时文件 + 原子 rename
            let mut file = StagedSyncFile::create(&save_path, Some(file_size), overwrite_policy)?;

            // Use retr callback for streaming download
            let start_time = Instant::now();
            let downloaded: i64 = ftp.retr(&path, |reader| {
                let mut buf = vec![0u8; 64 * 1024]; // 64KB buffer
                let mut total: i64 = 0;

                loop {
                    if token_for_block.is_cancelled() {
                        return Err(suppaftp::FtpError::ConnectionError(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "cancelled",
                        )));
                    }
                    let n = reader.read(&mut buf)
                        .map_err(|e| suppaftp::FtpError::ConnectionError(e))?;
                    if n == 0 {
                        break;
                    }

                    if total.saturating_add(n as i64) > file_size {
                        return Err(suppaftp::FtpError::ConnectionError(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "FTP response exceeded expected file size",
                        )));
                    }

                    file.write_all(&buf[..n])
                        .map_err(|e| suppaftp::FtpError::ConnectionError(e))?;

                    total += n as i64;
                }

                Ok(total)
            }).map_err(|e| format!("FTP download failed: {}", e))?;

            let elapsed = start_time.elapsed().as_secs_f64();

            // Disconnect
            let _ = ftp.quit();

            // Verify size
            if downloaded != file_size {
                return Err(format!("FTP download incomplete: {}/{} bytes", downloaded, file_size));
            }
            file.commit(overwrite_policy)?;

            Ok((downloaded, elapsed))
        }).await.map_err(|e| format!("FTP download thread error: {}", e))?;

        if token.is_cancelled() {
            return Err("cancelled".into());
        }

        match result {
            Ok((downloaded, elapsed)) => {
                // Update progress monitor
                monitor.set_total_bytes(downloaded);
                monitor.add_bytes(downloaded).await;

                let speed_mbps = if elapsed > 0.0 {
                    (downloaded as f64 / 1024.0 / 1024.0) / elapsed
                } else { 0.0 };

                eprintln!("FTP download complete: {:.2} MB, time: {:.1}s, speed: {:.2} MB/s",
                    downloaded as f64 / 1024.0 / 1024.0, elapsed, speed_mbps);

                Ok(())
            }
            Err(e) => Err(e.into())
        }
    }

    fn get_type(&self) -> String {
        "FTP".to_string()
    }

    async fn cancel(&mut self, _downloader: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

impl Default for FTPDownloader {
    fn default() -> Self {
        FTPDownloader {
            base: BaseDownloader::new(),
            monitor: Arc::new(PerformanceMonitor::new()),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ftp_url_valid() {
        let (addr, path, user, pass) = FTPDownloader::parse_ftp_url("ftp://user:pw@example.com:2121/dir/a.bin").unwrap();
        assert_eq!(addr, "example.com:2121");
        assert_eq!(path, "/dir/a.bin");
        assert_eq!(user, "user");
        assert_eq!(pass, "pw");
    }

    #[test]
    fn test_parse_ftp_url_rejects_ftps_and_other_schemes() {
        assert!(FTPDownloader::parse_ftp_url("ftps://example.com/a.bin").is_err());
        assert!(FTPDownloader::parse_ftp_url("http://example.com/a.bin").is_err());
        assert!(FTPDownloader::parse_ftp_url("ftp://").is_err());
    }
}
