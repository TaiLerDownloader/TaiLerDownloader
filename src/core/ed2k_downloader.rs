#![cfg(feature = "ed2k")]

use std::sync::Arc;
use tokio::sync::RwLock;

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{check_target_for_write, validate_file_size, validate_save_path, StagedFile, MAX_FILE_SIZE};

const ED2K_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// ED2K downloader implementation
/// Parses ed2k://|file|<name>|<size>|<hash>|/ format URLs
/// Converts ED2K to HTTP via public gateway: https://ed2k.lyoko.io/hash/<hash>
pub struct ED2KDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

/// Parsed ED2K link info
#[derive(Debug)]
struct Ed2kInfo {
    name: String,
    size: u64,
    hash: String,
}

impl ED2KDownloader {
    pub async fn new(config: Arc<RwLock<DownloadConfig>>) -> Self {
        let monitor = { config.read().await.monitor.clone() };
        ED2KDownloader {
            base: BaseDownloader {
                config: Some(config),
                running: true,
                ..Default::default()
            },
            monitor,
        }
    }

    /// Parse ed2k:// URL
    /// Format: ed2k://|file|<filename>|<filesize>|<md4hash>|/
    fn parse_ed2k_url(url: &str) -> Result<Ed2kInfo, String> {
        // Remove ed2k:// prefix
        let stripped = url.strip_prefix("ed2k://")
            .ok_or("Invalid ed2k:// URL")?;

        // Split by |: ["", "file", name, size, hash, "", ""]
        let parts: Vec<&str> = stripped.split('|').collect();

        if parts.len() < 5 {
            return Err(format!("Invalid ED2K URL format, insufficient parts: {}", url));
        }

        // Check type (currently only supports 'file')
        if parts[1] != "file" {
            return Err(format!("Unsupported ED2K type: '{}' (only 'file' supported)", parts[1]));
        }

        let _name = url::form_urlencoded::parse(parts[2].as_bytes())
            .next()
            .map(|(k, _)| k.into_owned())
            .unwrap_or_else(|| parts[2].to_string());
        // Simple URL decode (filename may have % encoding)
        let name = percent_decode(parts[2]);

        let size: u64 = parts[3].parse()
            .map_err(|_| format!("Failed to parse ED2K file size: '{}'", parts[3]))?;
        if size > i64::MAX as u64 {
            return Err(format!("ED2K file size too large: {}", size));
        }

        let hash = parts[4].to_string();
        if hash.len() != 32 {
            return Err(format!("Invalid ED2K hash length: {} (should be 32)", hash.len()));
        }
        // 仅允许 ASCII 字母数字，防止将路径分隔符、查询符等注入网关 URL
        if !hash.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(format!("Invalid ED2K hash: '{}' (must be 32 alphanumeric characters)", hash));
        }

        Ok(Ed2kInfo { name, size, hash })
    }
}

/// Simple URL percent-decode (handles %XX sequences only)
fn percent_decode(s: &str) -> String {
    let mut decoded_bytes = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i+1..i+3]) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    decoded_bytes.push(byte);
                    i += 3;
                    continue;
                }
            }
        }
        decoded_bytes.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(decoded_bytes).unwrap_or_default()
}

#[async_trait::async_trait]
impl Downloader for ED2KDownloader {
    async fn download(&mut self, task: &DownloadTask) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let ed2k_info = Self::parse_ed2k_url(&task.url)
            .map_err(|e| format!("Failed to parse ED2K URL: {}", e))?;
        validate_save_path(&task.save_path)?;
        {
            let overwrite_policy = self.base.config.as_ref().unwrap().read().await.overwrite_policy;
            check_target_for_write(&task.save_path, overwrite_policy)?;
        }
        let expected_size = i64::try_from(ed2k_info.size)
            .map_err(|_| format!("ED2K file size too large: {}", ed2k_info.size))?;
        validate_file_size(expected_size)
            .map_err(|e| format!("Invalid ED2K file size: {}", e))?;

        eprintln!("ED2K Download: {} ({} bytes, hash={})",
            ed2k_info.name, ed2k_info.size, ed2k_info.hash);

        self.monitor.set_total_bytes(expected_size);

        let config = self.base.config.as_ref().unwrap().clone();
        let token = config
            .read()
            .await
            .cancel_token
            .clone()
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        let proxy = super::http_downloader::current_proxy(&config).await;
        let client = super::http_downloader::get_client_for_config(&config, proxy.as_deref()).await?;

        // Build HTTP gateway URL (lyoko.io ED2K gateway)
        let gateway_url = format!("https://ed2k.lyoko.io/hash/{}", ed2k_info.hash);
        eprintln!("Downloading via HTTP gateway: {}", gateway_url);

        // Try gateway request, return friendly error on failure
        let response = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = super::http_downloader::send_request_with_redirects(
                &client,
                http::Method::GET,
                &gateway_url,
                reqwest::header::HeaderMap::new(),
                &token,
                &config,
            ) => match res {
                Ok(resp) => resp,
                Err(e) => return Err(format!("ED2K gateway request failed ({}): {}", gateway_url, e).into()),
            },
        };

        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "ED2K gateway returned HTTP {}: {}\n  hash={}\n  gateway={}",
                status.as_u16(), status.canonical_reason().unwrap_or("Unknown"),
                ed2k_info.hash, gateway_url
            ).into());
        }

        let total = match response.content_length() {
            Some(len) => {
                let len = i64::try_from(len)
                    .map_err(|_| format!("ED2K gateway Content-Length too large: {}", len))?;
                validate_file_size(len)
                    .map_err(|e| format!("Invalid ED2K response size: {}", e))?;
                len
            }
            None => expected_size,
        };
        self.monitor.set_total_bytes(total);

        let overwrite_policy = self.base.config.as_ref().unwrap().read().await.overwrite_policy;
        let mut staged = StagedFile::create(&task.save_path, Some(total), overwrite_policy).await?;

        let mut stream = response.bytes_stream();
        let mut downloaded: i64 = 0;
        let size_cap = if expected_size > 0 { expected_size } else { MAX_FILE_SIZE };

        use futures::StreamExt;
        use tokio::io::AsyncWriteExt;

        loop {
            let chunk = tokio::select! {
                _ = token.cancelled() => return Err("cancelled".into()),
                res = tokio::time::timeout(ED2K_RESPONSE_TIMEOUT, stream.next()) => match res {
                    Ok(item) => item,
                    Err(_) => return Err("ED2K gateway stream read timeout".into()),
                },
            };
            let bytes = match chunk {
                Some(Ok(bytes)) => bytes,
                Some(Err(e)) => return Err(format!("Stream read error: {}", e).into()),
                None => break,
            };
            if downloaded.saturating_add(bytes.len() as i64) > size_cap {
                return Err(format!(
                    "ED2K gateway response exceeded expected size ({} bytes)",
                    size_cap
                ).into());
            }
            staged.file_mut().write_all(&bytes).await
                .map_err(|e| format!("Write failed: {}", e))?;
            downloaded += bytes.len() as i64;
            self.monitor.add_bytes(bytes.len() as i64).await;
        }

        if expected_size > 0 && downloaded != expected_size {
            return Err(format!("ED2K download incomplete: {}/{} bytes", downloaded, expected_size).into());
        }

        staged.commit(overwrite_policy).await?;
        eprintln!("ED2K download complete: {:.2} MB ({})",
            downloaded as f64 / 1024.0 / 1024.0, ed2k_info.name);
        Ok(())
    }

    fn get_type(&self) -> String {
        "ED2K".to_string()
    }

    async fn cancel(&mut self, _downloader: Box<dyn Downloader>) {
        self.base.running = false;
    }

    async fn get_snapshot(&self) -> Option<Box<dyn std::any::Any>> {
        None
    }
}

impl Default for ED2KDownloader {
    fn default() -> Self {
        ED2KDownloader {
            base: BaseDownloader::new(),
            monitor: Arc::new(PerformanceMonitor::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── parse_ed2k_url ──

    #[test]
    fn test_parse_ed2k_basic() {
        let url = "ed2k://|file|test.iso|1073741824|A1B2C3D4E5F6G7H8A1B2C3D4E5F6G7H8|/";
        let info = ED2KDownloader::parse_ed2k_url(url).unwrap();
        assert_eq!(info.name, "test.iso");
        assert_eq!(info.size, 1073741824);
        assert_eq!(info.hash, "A1B2C3D4E5F6G7H8A1B2C3D4E5F6G7H8");
    }

    #[test]
    fn test_parse_ed2k_percent_encoded() {
        let url = "ed2k://|file|%E6%B5%8B%E8%AF%95.iso|1048576|ABCDEF1234567890ABCDEF1234567890|/";
        let info = ED2KDownloader::parse_ed2k_url(url).unwrap();
        assert_eq!(info.name, "测试.iso");
        assert_eq!(info.size, 1048576);
    }

    #[test]
    fn test_parse_ed2k_invalid_size() {
        let url = "ed2k://|file|test.iso|not_a_number|ABCDEF1234567890ABCDEF1234567890|/";
        let result = ED2KDownloader::parse_ed2k_url(url);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("size"));
    }

    #[test]
    fn test_parse_ed2k_invalid_hash_length() {
        let url = "ed2k://|file|test.iso|1024|SHORT|/";
        let result = ED2KDownloader::parse_ed2k_url(url);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("hash length"));
    }

    #[test]
    fn test_parse_ed2k_invalid_prefix() {
        let result = ED2KDownloader::parse_ed2k_url("http://example.com/file.zip");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid ed2k://"));
    }

    #[test]
    fn test_parse_ed2k_unsupported_type() {
        let url = "ed2k://|server|test|1|hash|/";
        let result = ED2KDownloader::parse_ed2k_url(url);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Unsupported"));
    }

    #[test]
    fn test_parse_ed2k_non_hex_hash_rejected() {
        let url = "ed2k://|file|test.iso|1024|../../../../../../../../../../../../../../|/";
        let result = ED2KDownloader::parse_ed2k_url(url);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid ED2K hash"));
    }

    #[test]
    fn test_parse_ed2k_size_overflow_rejected() {
        let url = "ed2k://|file|test.iso|18446744073709551615|ABCDEF1234567890ABCDEF1234567890|/";
        let result = ED2KDownloader::parse_ed2k_url(url);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("too large"));
    }

    #[test]
    fn test_parse_ed2k_empty_hash() {
        let url = "ed2k://|file|test.iso|1024||/";
        let result = ED2KDownloader::parse_ed2k_url(url);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_ed2k_very_large_size() {
        let url = "ed2k://|file|bigfile.iso|1099511627776|ABCDEF1234567890ABCDEF1234567890|/";
        let info = ED2KDownloader::parse_ed2k_url(url).unwrap();
        assert_eq!(info.size, 1099511627776); // 1 TB
    }

    // ── percent_decode ──

    #[test]
    fn test_percent_decode_ascii() {
        assert_eq!(percent_decode("hello.txt"), "hello.txt");
    }

    #[test]
    fn test_percent_decode_chinese() {
        assert_eq!(percent_decode("%E6%B5%8B%E8%AF%95.iso"), "测试.iso");
    }

    #[test]
    fn test_percent_decode_empty() {
        assert_eq!(percent_decode(""), "");
    }

    #[test]
    fn test_percent_decode_no_encoding() {
        assert_eq!(percent_decode("test file (1).zip"), "test file (1).zip");
    }

    #[test]
    fn test_percent_decode_invalid_hex() {
        // %XY where XY is not valid hex should remain as-is
        let result = percent_decode("%ZZtest");
        assert_eq!(result, "%ZZtest");
    }

    #[test]
    fn test_percent_decode_partial() {
        // trailing % with no following chars
        assert_eq!(percent_decode("test%"), "test%");
        // % followed by only 1 char
        assert_eq!(percent_decode("test%A"), "test%A");
    }
}