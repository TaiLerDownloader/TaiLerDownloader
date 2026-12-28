#![cfg(feature = "metalink")]

use std::sync::Arc;
use std::str::FromStr;
use tokio::sync::RwLock;
use sha2::Digest;
use futures::StreamExt;

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{create_download_file, validate_file_size, validate_save_path, MAX_FILE_SIZE};

/// Metalink 描述文件最大允许体积，防止恶意超大响应占满内存
const MAX_METALINK_XML_BYTES: usize = 4 * 1024 * 1024;
const METALINK_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Metalink Downloader
/// Supports Metalink 4.0 (.metalink / .meta4) format
/// Parses XML file to extract mirror URL list, selects best mirror for HTTP download
pub struct MetalinkDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

impl MetalinkDownloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };
        MetalinkDownloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
        }
    }

    fn verify_hashes(
        hashes: &[metalink::Hash],
        md5_hex: &str,
        sha256_hex: &str,
        sha512_hex: &str,
    ) -> bool {
        let mut saw_supported = false;
        for hash in hashes {
            let hash_type = hash.r#type.as_deref().unwrap_or("").trim().to_lowercase();
            let expected = hash.value.trim().to_lowercase();
            let actual = match hash_type.as_str() {
                "md5" => Some(md5_hex),
                "sha-256" | "sha256" => Some(sha256_hex),
                "sha-512" | "sha512" => Some(sha512_hex),
                _ => None,
            };
            if let Some(actual) = actual {
                saw_supported = true;
                if actual != expected {
                    return false;
                }
            }
        }
        // 提供了哈希却没有任何受支持算法时采取失败关闭策略
        hashes.is_empty() || saw_supported
    }
}

#[async_trait::async_trait]
impl Downloader for MetalinkDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let url = &task.url;
        let save_path = task.save_path.clone();
        validate_save_path(&save_path)?;
        super::http_downloader::validate_http_url(url)?;
        let config = self.base.config.as_ref().unwrap().clone();
        let token = config
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);

        eprintln!("Metalink download: {}", url);

        let proxy = super::http_downloader::current_proxy(&config).await;
        let client = super::http_downloader::get_client(proxy.as_deref()).await?;

        // 1. Get .metalink / .meta4 file content
        let meta_headers = super::http_downloader::build_request_headers(&config, task, None).await?;
        let meta_response = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                client.get(url).headers(meta_headers).send(),
            ) => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => return Err(format!("Failed to fetch Metalink file: {}", e).into()),
                Err(_) => return Err("Failed to fetch Metalink file: timeout".into()),
            }
        };

        if !meta_response.status().is_success() {
            return Err(format!("Failed to fetch Metalink file: HTTP {}", meta_response.status()).into());
        }

        // 限流读取 Metalink 描述内容，避免恶意超大响应导致内存耗尽
        let mut xml_bytes: Vec<u8> = Vec::new();
        let mut meta_stream = meta_response.bytes_stream();
        loop {
            let chunk = tokio::select! {
                _ = token.cancelled() => return Err("cancelled".into()),
                res = tokio::time::timeout(METALINK_BODY_TIMEOUT, meta_stream.next()) => match res {
                    Ok(v) => v,
                    Err(_) => return Err("Failed to read Metalink content: timeout".into()),
                }
            };
            match chunk {
                Some(Ok(bytes)) => {
                    if xml_bytes.len().saturating_add(bytes.len()) > MAX_METALINK_XML_BYTES {
                        return Err(format!(
                            "Metalink file too large (limit {} bytes)",
                            MAX_METALINK_XML_BYTES
                        ).into());
                    }
                    xml_bytes.extend_from_slice(&bytes);
                }
                Some(Err(e)) => return Err(format!("Failed to read Metalink content: {}", e).into()),
                None => break,
            }
        }
        let xml_text = String::from_utf8(xml_bytes)
            .map_err(|e| format!("Failed to read Metalink content: invalid UTF-8: {}", e))?;

        // 2. Parse Metalink XML
        let metalink = metalink::Metalink4::from_str(&xml_text)
            .map_err(|e| format!("Failed to parse Metalink: {}", e))?;

        if metalink.files.is_empty() {
            return Err("No file entries found in Metalink file".into());
        }

        // 3. Get first file entry (usually only one)
        let file_entry = &metalink.files[0];
        let file_name = &file_entry.name;

        eprintln!("Metalink file name: {}", file_name);
        let expected_size = match file_entry.size {
            Some(s) => {
                let size = i64::try_from(s)
                    .map_err(|_| format!("Metalink file size too large: {}", s))?;
                validate_file_size(size).map_err(|e| format!("Invalid Metalink file size: {}", e))?;
                Some(size)
            }
            None => None,
        };
        if let Some(size) = expected_size {
            eprintln!("Metalink file size: {} bytes ({:.2} MB)", size, size as f64 / 1024.0 / 1024.0);
            self.monitor.set_total_bytes(size);
        }

        // 4. Extract all HTTP(S) mirror URLs, sorted by priority
        let mut mirror_urls: Vec<(u32, String)> = file_entry.urls.iter()
            .filter_map(|u| {
                let url_str = u.value.trim().to_string();
                let parsed = url::Url::parse(&url_str).ok()?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().map(|h| h.is_empty()).unwrap_or(true) {
                    return None;
                }
                // Lower priority is better (Metalink spec)
                Some((u.priority.unwrap_or(999999), url_str))
            })
            .collect();

        mirror_urls.sort_by_key(|(priority, _)| *priority);

        if mirror_urls.is_empty() {
            return Err("No available HTTP(S) mirror URLs in Metalink".into());
        }

        eprintln!("Found {} mirror URLs, trying in priority order", mirror_urls.len());
        for (p, u) in &mirror_urls {
            eprintln!("  [priority {}] {}", p, u);
        }

        let mut last_error: Option<String> = None;
        for (_, mirror_url) in &mirror_urls {
            if token.is_cancelled() {
                return Err("cancelled".into());
            }
            eprintln!("Selected mirror: {}", mirror_url);
            let mirror_task = DownloadTask {
                url: mirror_url.clone(),
                save_path: save_path.clone(),
                show_name: task.show_name.clone(),
                id: task.id.clone(),
                headers: task.headers.clone(),
            };
            let headers = super::http_downloader::build_request_headers(&config, &mirror_task, None).await?;

            let response = match tokio::select! {
                _ = token.cancelled() => return Err("cancelled".into()),
                res = client.get(mirror_url).headers(headers).send() => res,
            } {
                Ok(resp) => resp,
                Err(e) => {
                    last_error = Some(format!("Metalink HTTP request failed ({}): {}", mirror_url, e));
                    eprintln!("{}", last_error.as_ref().unwrap());
                    continue;
                }
            };

            let status = response.status();
            if !status.is_success() {
                last_error = Some(format!("Metalink mirror {} returned HTTP {}", mirror_url, status));
                eprintln!("{}", last_error.as_ref().unwrap());
                continue;
            }

            let response_len = response.content_length()
                .and_then(|v| i64::try_from(v).ok());
            if let (Some(expected), Some(actual)) = (expected_size, response_len) {
                if expected != actual {
                    last_error = Some(format!("Metalink mirror {} size mismatch: expected {}, got {}", mirror_url, expected, actual));
                    eprintln!("{}", last_error.as_ref().unwrap());
                    continue;
                }
            }

            let total = response_len.unwrap_or(0);
            if total > 0 {
                self.monitor.set_total_bytes(total);
            }

            let mut file = match create_download_file(&save_path, expected_size).await {
                Ok(f) => f,
                Err(e) => return Err(e),
            };

            let mut stream = response.bytes_stream();
            let mut downloaded: i64 = 0;
            let mut md5_ctx = md5::Context::new();
            let mut sha256 = sha2::Sha256::new();
            let mut sha512 = sha2::Sha512::new();
            let mut stream_error: Option<String> = None;
            let size_cap = expected_size.unwrap_or(MAX_FILE_SIZE);

            use tokio::io::AsyncWriteExt;

            loop {
                let chunk = tokio::select! {
                    _ = token.cancelled() => return Err("cancelled".into()),
                    res = tokio::time::timeout(METALINK_BODY_TIMEOUT, stream.next()) => match res {
                        Ok(item) => item,
                        Err(_) => {
                            stream_error = Some("Stream read timeout".to_string());
                            break;
                        }
                    },
                };
                match chunk {
                    Some(Ok(bytes)) => {
                        if downloaded.saturating_add(bytes.len() as i64) > size_cap {
                            stream_error = Some(format!(
                                "Metalink mirror {} response exceeded expected size ({} bytes)",
                                mirror_url, size_cap
                            ));
                            break;
                        }
                        if let Err(e) = file.write_all(&bytes).await {
                            stream_error = Some(format!("Write failed: {}", e));
                            break;
                        }
                        downloaded += bytes.len() as i64;
                        md5_ctx.consume(&bytes);
                        sha256.update(&bytes);
                        sha512.update(&bytes);
                        self.monitor.add_bytes(bytes.len() as i64).await;
                    }
                    Some(Err(e)) => {
                        stream_error = Some(format!("Stream read error: {}", e));
                        break;
                    }
                    None => break,
                }
            }

            if let Some(err) = stream_error {
                last_error = Some(err);
                let _ = tokio::fs::remove_file(&save_path).await;
                continue;
            }

            if let Some(expected) = expected_size {
                if downloaded != expected {
                    last_error = Some(format!("Metalink size mismatch: expected {}, got {}", expected, downloaded));
                    eprintln!("{}", last_error.as_ref().unwrap());
                    let _ = tokio::fs::remove_file(&save_path).await;
                    continue;
                }
            }

            let md5_bytes: [u8; 16] = md5_ctx.finalize().into();
            let md5_hex = hex::encode(md5_bytes);
            let sha256_hex = hex::encode(sha256.finalize());
            let sha512_hex = hex::encode(sha512.finalize());
            if !Self::verify_hashes(&file_entry.hashes, &md5_hex, &sha256_hex, &sha512_hex) {
                last_error = Some(format!("Metalink hash mismatch for mirror {}", mirror_url));
                eprintln!("{}", last_error.as_ref().unwrap());
                let _ = tokio::fs::remove_file(&save_path).await;
                continue;
            }

            eprintln!("Metalink download complete: {:.2} MB", downloaded as f64 / 1024.0 / 1024.0);
            return Ok(());
        }

        Err(last_error.unwrap_or_else(|| "All Metalink mirrors failed".to_string()).into())
    }

    fn get_type(&self) -> String {
        "Metalink".to_string()
    }

    async fn cancel(&mut self, _downloader: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

impl Default for MetalinkDownloader {
    fn default() -> Self {
        MetalinkDownloader {
            base: BaseDownloader::new(),
            monitor: Arc::new(PerformanceMonitor::new()),
        }
    }
}
