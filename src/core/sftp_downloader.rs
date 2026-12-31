#![cfg(feature = "sftp")]

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{check_target_for_write, validate_file_size, validate_save_path, StagedFile, MAX_FILE_SIZE};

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

/// SSH 主机密钥校验策略：
/// - 默认严格模式：只接受已存在于 known_hosts 的主机密钥，拒绝未知主机（消除首次 TOFU）。
/// - 可通过环境变量 `TLD_SSH_KNOWN_HOSTS_LEARN=1` 显式开启首次学习并持久化（文件权限 0600）。
/// - 可用 `TLD_SSH_KNOWN_HOSTS` 指定自定义 known_hosts 文件路径。
#[derive(Debug, Clone)]
struct HostKeyPolicy {
    host: String,
    port: u16,
    known_hosts_path: Option<std::path::PathBuf>,
    allow_learn: bool,
}

impl HostKeyPolicy {
    fn new(
        host: String,
        port: u16,
        known_hosts_path: Option<std::path::PathBuf>,
        allow_learn: bool,
    ) -> Self {
        HostKeyPolicy { host, port, known_hosts_path, allow_learn }
    }

    fn default_known_hosts_path() -> Option<std::path::PathBuf> {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|v| !v.is_empty())
            .map(|home| std::path::PathBuf::from(home).join(".ssh").join("known_hosts"))
    }

    fn from_env(host: String, port: u16) -> Self {
        let path = std::env::var_os("TLD_SSH_KNOWN_HOSTS")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(Self::default_known_hosts_path);
        let allow_learn = std::env::var("TLD_SSH_KNOWN_HOSTS_LEARN")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false);
        Self::new(host, port, path, allow_learn)
    }

    fn prepare_known_hosts_file(path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create known_hosts directory: {}", e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        if !path.exists() {
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(path)
                .map_err(|e| format!("failed to create known_hosts file: {}", e))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
        Ok(())
    }

    /// 校验主机公钥；Ok(true)=接受，Ok(false)=拒绝，Err=说明失败原因
    fn verify(&self, public_key: &russh::keys::PublicKey) -> Result<bool, String> {
        let path = self
            .known_hosts_path
            .as_ref()
            .ok_or_else(|| "SSH known_hosts path unavailable (HOME not set)".to_string())?;
        let fp = format!("{:?}", public_key.fingerprint(russh::keys::HashAlg::Sha256));
        match russh::keys::check_known_hosts_path(&self.host, self.port, public_key, path) {
            Ok(true) => Ok(true),
            Ok(false) => {
                if self.allow_learn {
                    Self::prepare_known_hosts_file(path)?;
                    russh::keys::known_hosts::learn_known_hosts_path(&self.host, self.port, public_key, path)
                        .map_err(|e| format!("failed to learn SSH host key: {:?}", e))?;
                    match russh::keys::check_known_hosts_path(&self.host, self.port, public_key, path) {
                        Ok(true) => {
                            eprintln!("[SECURITY] Learned new SSH host key for {}:{} ({})", self.host, self.port, fp);
                            Ok(true)
                        }
                        _ => Err("failed to verify learned SSH host key".to_string()),
                    }
                } else {
                    Err(format!(
                        "Unknown SSH host key for {}:{} (fingerprint {}). Add it to {} or set TLD_SSH_KNOWN_HOSTS_LEARN=1 to trust on first use",
                        self.host,
                        self.port,
                        fp,
                        path.display()
                    ))
                }
            }
            Err(e) => Err(format!(
                "SSH host key verification failed for {}:{}: {:?}",
                self.host, self.port, e
            )),
        }
    }
}

/// SSH Handler with strict host key verification
#[derive(Clone)]
struct SshHandler {
    policy: HostKeyPolicy,
}

impl SshHandler {
    fn new(host: String, port: u16) -> Self {
        SshHandler { policy: HostKeyPolicy::from_env(host, port) }
    }
}

#[async_trait::async_trait]
impl russh::client::Handler for SshHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        let policy = self.policy.clone();

        async move {
            let public_key = server_public_key.public_key();
            match policy.verify(&public_key) {
                Ok(accepted) => Ok(accepted),
                Err(e) => {
                    eprintln!("[SECURITY] {}", e);
                    Ok(false)
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl Downloader for SFTPDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (host, port, remote_path, username, password) = Self::parse_sftp_url(&task.url)?;
        let save_path = task.save_path.clone();
        validate_save_path(&save_path)?;
        let overwrite_policy = self.base.config.as_ref().unwrap().read().await.overwrite_policy;
        check_target_for_write(&save_path, overwrite_policy)?;
        let monitor = self.monitor.clone();
        let config_ref = self.base.config.as_ref().unwrap().clone();
        let parsed_url = url::Url::parse(&task.url).map_err(|e| format!("Invalid SFTP URL: {}", e))?;
        let host_policy = config_ref.read().await.host_policy.clone();
        host_policy.validate_url(&parsed_url).await?;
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
        // 固定 DNS 解析结果并连接校验过的 SocketAddr，消除预校验与 russh 内部解析之间的 TOCTOU
        let addrs = host_policy.resolve_checked(&host, port).await?;
        let mut session = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(Duration::from_secs(30), async {
                let mut last_err: Option<String> = None;
                for addr in &addrs {
                    match tokio::net::TcpStream::connect(addr).await {
                        Ok(stream) => {
                            let _ = stream.set_nodelay(true);
                            match russh::client::connect_stream(config.clone(), stream, handler.clone()).await {
                                Ok(session) => return Ok(session),
                                Err(e) => last_err = Some(format!("SSH failed: {}", e)),
                            }
                        }
                        Err(e) => last_err = Some(format!("SSH connect failed: {}", e)),
                    }
                }
                Err(last_err.unwrap_or_else(|| "SSH connect failed: no address".to_string()))
            }) => match res {
                Ok(Ok(session)) => session,
                Ok(Err(e)) => return Err(e.into()),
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

        let mut staged_file = StagedFile::create(&save_path, Some(file_size), overwrite_policy).await?;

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
            staged_file.file_mut().write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
            downloaded += n as i64;
        }

        let elapsed = start_time.elapsed().as_secs_f64();

        if file_size > 0 && downloaded != file_size {
            return Err(format!("Incomplete: {}/{}", downloaded, file_size).into());
        }
        staged_file.commit(overwrite_policy).await?;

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

    const TEST_KEY_1: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const TEST_KEY_2: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G2sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    fn test_temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tld_sftp_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_host_key_policy_rejects_unknown_by_default() {
        let dir = test_temp_dir("unknown");
        let kh = dir.join("known_hosts");
        let key = russh::keys::PublicKey::from_openssh(TEST_KEY_1).unwrap();
        let policy = HostKeyPolicy::new("example.com".to_string(), 2222, Some(kh.clone()), false);
        assert!(policy.verify(&key).is_err(), "首次未知主机密钥默认必须拒绝");
        assert!(!kh.exists(), "严格模式不应写入 known_hosts");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_host_key_policy_accepts_matching_and_rejects_changed() {
        let dir = test_temp_dir("match");
        let kh = dir.join("known_hosts");
        let key1 = russh::keys::PublicKey::from_openssh(TEST_KEY_1).unwrap();
        let key2 = russh::keys::PublicKey::from_openssh(TEST_KEY_2).unwrap();
        let policy = HostKeyPolicy::new("example.com".to_string(), 2222, Some(kh.clone()), true);
        assert!(policy.verify(&key1).unwrap(), "显式 learn 模式应接受并写入新密钥");
        assert!(kh.exists());

        let strict = HostKeyPolicy::new("example.com".to_string(), 2222, Some(kh.clone()), false);
        assert!(strict.verify(&key1).unwrap(), "已记录密钥应通过校验");
        assert!(strict.verify(&key2).is_err(), "主机密钥变化必须拒绝");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_host_key_policy_learn_sets_restrictive_permissions() {
        let dir = test_temp_dir("perm");
        let kh = dir.join("sub").join("known_hosts");
        let key = russh::keys::PublicKey::from_openssh(TEST_KEY_1).unwrap();
        let policy = HostKeyPolicy::new("example.com".to_string(), 22, Some(kh.clone()), true);
        assert!(policy.verify(&key).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&kh).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "known_hosts 文件权限应为 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
