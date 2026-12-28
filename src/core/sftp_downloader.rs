#![cfg(feature = "sftp")]

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{create_download_file, validate_file_size, validate_save_path, MAX_FILE_SIZE};

pub struct SFTPDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

impl SFTPDownloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };

        SFTPDownloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
        }
    }

    fn parse_sftp_url(url: &str) -> Result<(String, u16, String, String, String), Box<dyn std::error::Error + Send + Sync>> {
        let parsed = url::Url::parse(url)
            .map_err(|e| format!("Invalid SFTP URL: {}", e))?;

        if parsed.scheme() != "sftp" {
            return Err(format!("Invalid SFTP URL scheme '{}'", parsed.scheme()).into());
        }

        let host = parsed.host_str()
            .ok_or("SFTP URL missing host")?;
        if host.is_empty() {
            return Err("SFTP URL missing host".into());
        }
        let host = host.to_string();
        let port = parsed.port().unwrap_or(22);
        if port == 0 {
            return Err("Invalid SFTP port".into());
        }
        let path = parsed.path().to_string();
        let username = if parsed.username().is_empty() {
            "root".to_string()
        } else {
            parsed.username().to_string()
        };
        let password = parsed.password().unwrap_or("").to_string();

        if path.is_empty() || path == "/" {
            return Err("SFTP URL missing file path".into());
        }

        Ok((host, port, path, username, password))
    }
}

/// KnownHosts - stores verified host key fingerprints
struct KnownHosts {
    keys: tokio::sync::RwLock<HashMap<String, String>>,
}

impl KnownHosts {
    fn new() -> Self {
        KnownHosts { keys: tokio::sync::RwLock::new(HashMap::new()) }
    }

    async fn add(&self, host: String, fingerprint: String) {
        self.keys.write().await.insert(host, fingerprint);
    }

    async fn get(&self, host: &str) -> Option<String> {
        self.keys.read().await.get(host).cloned()
    }
}

static KNOWN_HOSTS: once_cell::sync::Lazy<KnownHosts> = once_cell::sync::Lazy::new(KnownHosts::new);

/// SSH Handler with host key verification
struct SshHandler {
    host: String,
    port: u16,
    host_id: String,
    accept_new: std::sync::atomic::AtomicBool,
}

impl SshHandler {
    fn new(host: String, port: u16) -> Self {
        let host_id = format!("{}:{}", host, port);
        SshHandler {
            host,
            port,
            host_id,
            accept_new: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn allow_new(&self) {
        self.accept_new.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// 用户标准 known_hosts 文件路径（仅读取，不主动写入）
    fn user_known_hosts_path() -> Option<std::path::PathBuf> {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home| std::path::PathBuf::from(home).join(".ssh").join("known_hosts"))
    }
}

#[async_trait::async_trait]
impl russh::client::Handler for SshHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        let host = self.host.clone();
        let port = self.port;
        let host_id = self.host_id.clone();
        let accept = self.accept_new.load(std::sync::atomic::Ordering::SeqCst);

        async move {
            let public_key = server_public_key.public_key();
            let algo = format!("{:?}", public_key.algorithm());
            let fp = format!("{:?}", public_key.fingerprint(russh::keys::HashAlg::Sha256));

            // 优先校验用户标准 known_hosts；命中但不匹配时直接拒绝连接
            if let Some(kh_path) = SshHandler::user_known_hosts_path() {
                if kh_path.is_file() {
                    match russh::keys::check_known_hosts_path(&host, port, &public_key, &kh_path) {
                        Ok(true) => {
                            KNOWN_HOSTS.add(host_id.clone(), fp.clone()).await;
                            return Ok(true);
                        }
                        Ok(false) => {}
                        Err(e) => {
                            eprintln!("[SECURITY] SSH host key verification failed for {}:{}: {:?}", host, port, e);
                            return Ok(false);
                        }
                    }
                }
            }

            if let Some(saved) = KNOWN_HOSTS.get(&host_id).await {
                let accepted = saved == fp;
                if !accepted {
                    eprintln!("[SECURITY] Host key changed for {}", host_id);
                }
                return Ok(accepted);
            }

            eprintln!("[SECURITY] New SSH host key: {} ({})", host_id, algo);
            eprintln!("  Fingerprint: {}", fp);

            KNOWN_HOSTS.add(host_id, fp).await;
            Ok(accept)
        }
    }
}

#[async_trait::async_trait]
impl Downloader for SFTPDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (host, port, remote_path, username, password) = Self::parse_sftp_url(&task.url)?;
        let save_path = task.save_path.clone();
        validate_save_path(&save_path)?;
        let monitor = self.monitor.clone();
        let config_ref = self.base.config.as_ref().unwrap().clone();
        let token = config_ref
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);

        eprintln!("SFTP connecting: {}@{}:{}", username, host, port);

        let mut ssh_config = russh::client::Config::default();
        ssh_config.inactivity_timeout = Some(Duration::from_secs(60));
        ssh_config.keepalive_interval = Some(Duration::from_secs(15));
        ssh_config.keepalive_max = 3;
        ssh_config.nodelay = true;
        let config = Arc::new(ssh_config);

        let handler = SshHandler::new(host.clone(), port);
        handler.allow_new();
        let mut session = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(
                Duration::from_secs(30),
                russh::client::connect(config, (host.as_str(), port), handler),
            ) => match res {
                Ok(Ok(session)) => session,
                Ok(Err(e)) => return Err(format!("SSH failed: {}", e).into()),
                Err(_) => return Err("SSH connect timed out".into()),
            }
        };

        let auth_result = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(
                Duration::from_secs(30),
                session.authenticate_password(&username, &password),
            ) => match res {
                Ok(Ok(result)) => result,
                Ok(Err(e)) => return Err(format!("Auth failed: {}", e).into()),
                Err(_) => return Err("SSH auth timed out".into()),
            }
        };

        if !auth_result.success() {
            return Err("Auth rejected".into());
        }

        let channel = session.channel_open_session()
            .await
            .map_err(|e| format!("Channel failed: {}", e))?;

        channel.request_subsystem(true, "sftp")
            .await
            .map_err(|e| format!("SFTP failed: {}", e))?;

        let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
            .await
            .map_err(|e| format!("SFTP init failed: {}", e))?;

        let metadata = sftp.metadata(&remote_path)
            .await
            .map_err(|e| format!("Metadata failed: {}", e))?;

        let file_size_u64 = metadata.size.unwrap_or(0);
        let file_size = i64::try_from(file_size_u64)
            .map_err(|_| format!("SFTP file size too large: {}", file_size_u64))?;
        validate_file_size(file_size)
            .map_err(|e| format!("Invalid SFTP file size: {}", e))?;
        // 服务端未返回 size 时仍按全局上限限制写入量
        let size_cap = if metadata.size.is_some() { file_size } else { MAX_FILE_SIZE };

        let mut remote_file = sftp.open(&remote_path)
            .await
            .map_err(|e| format!("Open failed: {}", e))?;

        let mut local_file = create_download_file(&save_path, Some(file_size)).await?;

        let start_time = Instant::now();
        let mut downloaded: i64 = 0;

        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if token.is_cancelled() {
                return Err("cancelled".into());
            }
            let n = tokio::select! {
                _ = token.cancelled() => return Err("cancelled".into()),
                res = tokio::time::timeout(Duration::from_secs(30), remote_file.read(&mut buf)) => match res {
                    Ok(r) => r.map_err(|e| e.to_string())?,
                    Err(_) => return Err("SFTP read timed out".into()),
                }
            };
            if n == 0 { break; }
            if downloaded.saturating_add(n as i64) > size_cap {
                return Err(format!("SFTP response exceeded expected file size ({} bytes)", size_cap).into());
            }
            local_file.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
            downloaded += n as i64;
        }

        local_file.flush().await.map_err(|e| e.to_string())?;
        let elapsed = start_time.elapsed().as_secs_f64();

        if file_size > 0 && downloaded != file_size {
            return Err(format!("Incomplete: {}/{}", downloaded, file_size).into());
        }

        monitor.set_total_bytes(downloaded);
        monitor.add_bytes(downloaded).await;

        eprintln!("Done: {:.2}MB {:.1}s", downloaded as f64 / 1048576.0, elapsed);

        let _ = session.disconnect(russh::Disconnect::ByApplication, "", "en").await;
        Ok(())
    }

    fn get_type(&self) -> String { "SFTP".to_string() }

    async fn cancel(&mut self, _: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> { None }
}

impl Default for SFTPDownloader {
    fn default() -> Self {
        SFTPDownloader { base: BaseDownloader::new(), monitor: Arc::new(PerformanceMonitor::new()) }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_sftp_url_valid() {
        let (host, port, path, user, pass) = SFTPDownloader::parse_sftp_url("sftp://user:pw@example.com:2222/a/b.bin").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 2222);
        assert_eq!(path, "/a/b.bin");
        assert_eq!(user, "user");
        assert_eq!(pass, "pw");
    }

    #[test]
    fn test_parse_sftp_url_rejects_invalid() {
        assert!(SFTPDownloader::parse_sftp_url("ftp://example.com/a.bin").is_err());
        assert!(SFTPDownloader::parse_sftp_url("sftp://example.com/").is_err());
        assert!(SFTPDownloader::parse_sftp_url("sftp:///a.bin").is_err());
    }
}
