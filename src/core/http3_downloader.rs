#![cfg(feature = "http3")]

use std::sync::Arc;
use std::net::SocketAddr;
use tokio::sync::RwLock;
use bytes::Buf;
use rustls::crypto::aws_lc_rs;

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{check_target_for_write, validate_file_size, validate_save_path, StagedFile, MAX_FILE_SIZE};

const H3_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// HTTP/3 downloader
// Uses QUIC (quinn) + HTTP/3 (h3) for downloads
// Can fallback to HTTPDownloader on failure
pub struct HTTP3Downloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

impl HTTP3Downloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };
        HTTP3Downloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
        }
    }

    /// Build rustls TLS config for QUIC
    fn build_tls_config() -> Result<Arc<rustls::ClientConfig>, Box<dyn std::error::Error + Send + Sync>> {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

        let provider = Arc::new(aws_lc_rs::default_provider());

        let tls_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS protocol versions failed: {}", e))?
            .with_root_certificates(root_store)
            .with_no_client_auth();

        Ok(Arc::new(tls_config))
    }

    /// Build QUIC endpoint
    fn build_quic_endpoint() -> Result<quinn::Endpoint, Box<dyn std::error::Error + Send + Sync>> {
        let tls_config = Self::build_tls_config()?;

        let quic_client_config = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls_config.as_ref().clone())
                .map_err(|e| format!("QUIC TLS config failed: {}", e))?
        ));

        let bind_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let mut endpoint = quinn::Endpoint::client(bind_addr)
            .map_err(|e| format!("Failed to create QUIC endpoint: {}", e))?;

        endpoint.set_default_client_config(quic_client_config);
        Ok(endpoint)
    }

    async fn download_h3(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let url_str = &task.url;
        validate_save_path(&task.save_path)?;
        let config = self.base.config.as_ref().unwrap().clone();
        let token = config
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        if token.is_cancelled() {
            return Err("cancelled".into());
        }
        let (user_agent, global_headers) = {
            let cfg = config.read().await;
            (cfg.user_agent.clone(), cfg.headers.clone())
        };

        // Parse URL：HTTP/3 必须使用 HTTPS（QUIC 依赖 TLS 证书校验）
        let url = super::http_downloader::validate_http_url(url_str)
            .map_err(|e| format!("Failed to parse URL: {}", e))?;
        if url.scheme() != "https" {
            return Err("HTTP/3 requires an https:// URL".into());
        }
        // HTTP/3（QUIC）不走 HTTP 代理：配置代理时必须回退到 HTTP 下载器，避免绕过代理
        let proxy_configured = config
            .read()
            .await
            .proxy_url
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false);
        if proxy_configured {
            return Err("HTTP/3 skipped because proxy is configured; falling back to HTTP".into());
        }
        let host_policy = config.read().await.host_policy.clone();
        host_policy.validate_url(&url).await?;

        let host = url.host_str()
            .ok_or("URL missing host")?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = url.port().unwrap_or(443);
        let path = url.path().to_string();
        let query = url.query().map(|q| format!("?{}", q)).unwrap_or_default();
        let full_path = format!("{}{}", path, query);

        eprintln!("HTTP/3 Download: {}:{}{}", host, port, full_path);

        // Build QUIC endpoint
        let endpoint = Self::build_quic_endpoint()
            .map_err(|e| format!("Failed to build QUIC endpoint: {}", e))?;

        // DNS 解析并经过主机策略检查（block_private 时拒绝任何私网解析结果，
        // 且直接连接到本次校验过的地址，消除解析与建连之间的 TOCTOU）
        let server_addrs = host_policy.resolve_checked(&host, port).await
            .map_err(|e| format!("DNS resolution rejected ({}): {}", host, e))?;
        let server_addr = *server_addrs.first()
            .ok_or_else(|| format!("Failed to resolve host: {}", host))?;

        // Establish QUIC connection
        let connecting = endpoint.connect(server_addr, &host)
            .map_err(|e| format!("Failed to initiate QUIC connection: {}", e))?;

        let quic_conn = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(std::time::Duration::from_secs(4), connecting) => {
                match res {
                    Ok(Ok(conn)) => conn,
                    Ok(Err(e)) => return Err(format!("QUIC handshake failed: {}", e).into()),
                    Err(_) => return Err("QUIC handshake timeout".into()),
                }
            }
        };

        eprintln!("HTTP/3 QUIC handshake successful ({})", server_addr);

        // Establish h3 connection
        let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(quic_conn))
            .await
            .map_err(|e| format!("Failed to establish HTTP/3 connection: {}", e))?;

        // Drive connection in background（连接结束或提前返回时自动中止，避免任务泄漏）
        let _driver_task = AbortOnDrop(tokio::spawn(async move {
            let _ = futures::future::poll_fn(|cx| driver.poll_close(cx)).await;
        }));

        // Build HTTP/3 GET request
        let ua = if user_agent.trim().is_empty() {
            "TTHSDNext/1.0 (HTTP/3)".to_string()
        } else {
            user_agent
        };
        let mut request_builder = http::Request::builder()
            .method(http::Method::GET)
            .uri(url_str.as_str())
            .header("host", &host)
            .header("user-agent", ua)
            .header("accept", "*/*");
        for (key, value) in global_headers.iter().chain(task.headers.iter()) {
            request_builder = request_builder.header(key.as_str(), value.as_str());
        }
        let request = request_builder
            .body(())
            .map_err(|e| format!("Failed to build HTTP/3 request: {}", e))?;

        let mut stream = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(H3_RESPONSE_TIMEOUT, send_request.send_request(request)) => match res {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => return Err(format!("Failed to send HTTP/3 request: {}", e).into()),
                Err(_) => return Err("HTTP/3 request timed out".into()),
            }
        };

        tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(H3_RESPONSE_TIMEOUT, stream.finish()) => match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(format!("Failed to end HTTP/3 stream: {}", e).into()),
                Err(_) => return Err("HTTP/3 request finish timed out".into()),
            }
        }

        // Read response
        let response = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(H3_RESPONSE_TIMEOUT, stream.recv_response()) => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => return Err(format!("Failed to receive HTTP/3 response: {}", e).into()),
                Err(_) => return Err("HTTP/3 response timed out".into()),
            }
        };

        let status = response.status();
        eprintln!("HTTP/3 response status: {}", status);

        if !status.is_success() {
            return Err(format!("HTTP/3 server returned error: {}", status).into());
        }

        // Get Content-Length from response headers
        let total = response.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if total < 0 {
            return Err("HTTP/3 response has negative Content-Length".into());
        }
        if total > 0 {
            validate_file_size(total).map_err(|e| format!("Invalid remote file size: {}", e))?;
            self.monitor.set_total_bytes(total);
        }

        let overwrite_policy = self.base.config.as_ref().unwrap().read().await.overwrite_policy;
        // 临时文件 + 原子 rename
        let mut staged = StagedFile::create(&task.save_path, Some(total), overwrite_policy).await?;

        // Stream response body
        let mut downloaded: i64 = 0;
        let cap = if total > 0 { total } else { MAX_FILE_SIZE };

        loop {
            let data = tokio::select! {
                _ = token.cancelled() => return Err("cancelled".into()),
                res = tokio::time::timeout(H3_RESPONSE_TIMEOUT, stream.recv_data()) => match res {
                    Ok(Ok(Some(data))) => data,
                    Ok(Ok(None)) => break,
                    Ok(Err(e)) => return Err(format!("HTTP/3 data read error: {}", e).into()),
                    Err(_) => return Err("HTTP/3 data read timed out".into()),
                }
            };

            use tokio::io::AsyncWriteExt;
            let mut data = data;
            while data.has_remaining() {
                let chunk_len = data.remaining().min(65536);
                if downloaded.saturating_add(chunk_len as i64) > cap {
                    return Err(format!("HTTP/3 response exceeded expected size ({} bytes)", cap).into());
                }
                let chunk = data.chunk()[..chunk_len].to_vec();
                staged.file_mut().write_all(&chunk).await
                    .map_err(|e| format!("Failed to write file: {}", e))?;
                data.advance(chunk_len);
                downloaded += chunk_len as i64;
                self.monitor.add_bytes(chunk_len as i64).await;
            }
        }

        if total > 0 && downloaded != total {
            return Err(format!("HTTP/3 download incomplete: {}/{} bytes", downloaded, total).into());
        }

        staged.commit(overwrite_policy).await?;
        eprintln!("HTTP/3 download complete: {:.2} MB", downloaded as f64 / 1024.0 / 1024.0);
        Ok(())
    }
}

#[async_trait::async_trait]
impl Downloader for HTTP3Downloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config = self.base.config.as_ref().unwrap().clone();
        let token = config
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        {
            let overwrite_policy = config.read().await.overwrite_policy;
            check_target_for_write(&task.save_path, overwrite_policy)?;
        }

        match self.download_h3(task).await {
            Ok(()) => Ok(()),
            Err(e) => {
                if e.to_string() == "cancelled" || token.is_cancelled() {
                    return Err(e);
                }
                eprintln!("HTTP/3 download failed ({}), falling back to HTTP", e);
                let mut http = super::http_downloader::HTTPDownloader::new(config).await;
                http.download(task).await
            }
        }
    }

    fn get_type(&self) -> String {
        "HTTP/3".to_string()
    }

    async fn cancel(&mut self, _downloader: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

impl Default for HTTP3Downloader {
    fn default() -> Self {
        HTTP3Downloader {
            base: BaseDownloader::new(),
            monitor: Arc::new(PerformanceMonitor::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_http3_skips_when_proxy_configured() {
        use super::super::downloader::{DownloadConfig, DownloadTask};
        let task = DownloadTask {
            url: "https://example.invalid/file.bin".to_string(),
            save_path: "/tmp/tld_h3_proxy.bin".to_string(),
            show_name: "h3".to_string(),
            id: "1".to_string(),
            headers: std::collections::HashMap::new(),
        };
        let mut cfg = DownloadConfig::new(
            vec![task.clone()], 1, 1, None, false, None, None, "ua".to_string(), std::collections::HashMap::new(),
        );
        cfg.proxy_url = Some("http://127.0.0.1:8080".to_string());
        let config = Arc::new(RwLock::new(cfg));
        let mut d = HTTP3Downloader::new(config).await;
        let err = d.download_h3(&task).await.unwrap_err().to_string();
        assert!(err.contains("proxy"), "配置代理时 HTTP/3 应回退 HTTP: {}", err);
    }

    #[tokio::test]
    async fn test_build_quic_endpoint_succeeds_in_runtime() {
        let endpoint = HTTP3Downloader::build_quic_endpoint()
            .expect("QUIC endpoint should be created inside a Tokio runtime");
        drop(endpoint);
    }
}
