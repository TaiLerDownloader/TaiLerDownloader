#![cfg(feature = "metalink")]

use std::sync::Arc;
use tokio::sync::RwLock;
use sha2::Digest;
use futures::StreamExt;

use super::downloader_interface::{Downloader, BaseDownloader};
use super::downloader::{DownloadTask, DownloadConfig};
use super::performance_monitor::PerformanceMonitor;
use super::file_utils::{check_target_for_write, validate_file_size, validate_save_path, StagedFile, MAX_FILE_SIZE};

/// Metalink 描述文件最大允许体积，防止恶意超大响应占满内存
const MAX_METALINK_XML_BYTES: usize = 4 * 1024 * 1024;
/// XML 最大嵌套深度，防御深层嵌套导致的栈/CPU 消耗
const MAX_METALINK_XML_DEPTH: usize = 64;
/// 单个 file 条目内各类子元素数量上限
const MAX_HASHES_PER_FILE: usize = 64;
const MAX_URLS_PER_FILE: usize = 256;
const MAX_METAURLS_PER_FILE: usize = 64;
const MAX_PIECES_HASHES: usize = 200_000;
const MAX_VALUE_LEN: usize = 8192;
const MAX_HASH_VALUE_LEN: usize = 512;
const METALINK_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 允许的 Metalink 命名空间（4.0 标准与历史上 metalinker.org 命名空间）
const ALLOWED_METALINK_NAMESPACES: &[&str] = &[
    "urn:ietf:params:xml:ns:metalink",
    "http://www.metalinker.org/",
    "https://www.metalinker.org/",
    "http://www.metalinker.org",
    "https://www.metalinker.org",
];

/// 本地最小 Metalink 4.0 解析结果（仅保留下载实际使用的字段）
#[derive(Debug, Clone)]
struct ParsedHash {
    r#type: Option<String>,
    value: String,
}

#[derive(Debug, Clone)]
struct ParsedUrl {
    priority: Option<u32>,
    value: String,
}

#[derive(Debug, Clone)]
struct ParsedMetaUrl {
    mediatype: Option<String>,
    priority: Option<u32>,
    value: String,
}

/// 分片哈希元信息（当前仅解析保留，供校验/兼容性测试使用）
#[allow(dead_code)]
#[derive(Debug, Clone)]
struct ParsedPieces {
    length: Option<u64>,
    r#type: Option<String>,
    hashes: Vec<String>,
}

#[derive(Debug, Clone)]
struct ParsedFile {
    name: String,
    size: Option<u64>,
    hashes: Vec<ParsedHash>,
    urls: Vec<ParsedUrl>,
    metaurls: Vec<ParsedMetaUrl>,
    pieces: Option<ParsedPieces>,
}

enum FieldKind {
    Size,
    Hash(Option<String>),
    Url(Option<u32>),
    MetaUrl(Option<String>, Option<u32>),
}

fn xml_attr_value(
    element: &quick_xml::events::BytesStart<'_>,
    name: &[u8],
) -> Result<Option<String>, String> {
    for attr in element.attributes() {
        let attr = attr.map_err(|e| format!("Failed to parse Metalink attribute: {}", e))?;
        if attr.key.local_name().as_ref() == name {
            let value = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|e| format!("Failed to parse Metalink attribute: {}", e))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

/// 校验根元素命名空间：允许标准 Metalink 命名空间、历史命名空间或缺省命名空间；
/// 拒绝未知命名空间与未声明的根前缀，避免把任意 XML 误当 Metalink 解析。
fn validate_root_namespace(element: &quick_xml::events::BytesStart<'_>) -> Result<(), String> {
    let raw_name = element.name();
    let raw = std::str::from_utf8(raw_name.as_ref())
        .map_err(|_| "Failed to parse Metalink: invalid root element name".to_string())?;
    let prefix = raw.split_once(':').map(|(p, _)| p).unwrap_or("");
    let mut root_ns: Option<String> = None;

    for attr in element.attributes() {
        let attr = attr.map_err(|e| format!("Failed to parse Metalink attribute: {}", e))?;
        let key = attr.key.as_ref();
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|e| format!("Failed to parse Metalink attribute: {}", e))?
            .into_owned();
        if key == b"xmlns" {
            root_ns = Some(value);
        } else if let Some(declared_prefix) = key.strip_prefix(b"xmlns:") {
            if !prefix.is_empty() && declared_prefix == prefix.as_bytes() {
                root_ns = Some(value);
            }
        }
    }

    if let Some(ns) = root_ns {
        if !ALLOWED_METALINK_NAMESPACES.contains(&ns.trim()) {
            return Err(format!("Failed to parse Metalink: unsupported namespace '{}'", ns));
        }
    } else if !prefix.is_empty() {
        return Err(format!(
            "Failed to parse Metalink: undeclared namespace prefix '{}'",
            prefix
        ));
    }
    Ok(())
}

fn validate_hash_value(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_HASH_VALUE_LEN {
        return Err("Failed to parse Metalink: invalid hash value length".to_string());
    }
    if !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '=' || c == '+' || c == '/') {
        return Err("Failed to parse Metalink: invalid character in hash value".to_string());
    }
    Ok(())
}

fn parse_metalink_xml(xml: &str) -> Result<Vec<ParsedFile>, String> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    if xml.len() > MAX_METALINK_XML_BYTES {
        return Err(format!(
            "Metalink file too large (limit {} bytes)",
            MAX_METALINK_XML_BYTES
        ));
    }

    let mut reader = Reader::from_str(xml);
    let mut files: Vec<ParsedFile> = Vec::new();
    let mut saw_root = false;
    let mut saw_file = false;
    let mut open_elements: usize = 0;
    let mut depth: usize = 0;
    let mut in_first_file = false;
    let mut nested_depth: usize = 0;
    let mut current_file: Option<ParsedFile> = None;
    let mut field: Option<(FieldKind, String)> = None;
    let mut pieces: Option<ParsedPieces> = None;
    let mut in_piece_hash = false;
    let mut piece_hash_buf = String::new();

    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("Failed to parse Metalink: {}", e))?;
        match event {
            Event::Start(element) => {
                open_elements = open_elements.saturating_add(1);
                depth += 1;
                if depth > MAX_METALINK_XML_DEPTH {
                    return Err(format!(
                        "Failed to parse Metalink: maximum nesting depth ({}) exceeded",
                        MAX_METALINK_XML_DEPTH
                    ));
                }
                let local = element.local_name();
                let name = local.as_ref();
                if !saw_root {
                    if name != b"metalink" {
                        return Err("Failed to parse Metalink: root element is not metalink".to_string());
                    }
                    validate_root_namespace(&element)?;
                    saw_root = true;
                    continue;
                }
                if in_first_file {
                    if pieces.is_some() {
                        if nested_depth == 0 && !in_piece_hash && name == b"hash" {
                            in_piece_hash = true;
                            piece_hash_buf.clear();
                        } else {
                            nested_depth += 1;
                        }
                    } else if nested_depth == 0 && field.is_none() {
                        match name {
                            b"size" => field = Some((FieldKind::Size, String::new())),
                            b"hash" => {
                                let hash_type = xml_attr_value(&element, b"type")?;
                                field = Some((FieldKind::Hash(hash_type), String::new()));
                            }
                            b"url" => {
                                let priority = xml_attr_value(&element, b"priority")?
                                    .and_then(|v| v.trim().parse::<u32>().ok());
                                field = Some((FieldKind::Url(priority), String::new()));
                            }
                            b"metaurl" => {
                                let mediatype = xml_attr_value(&element, b"mediatype")?;
                                let priority = xml_attr_value(&element, b"priority")?
                                    .and_then(|v| v.trim().parse::<u32>().ok());
                                field = Some((FieldKind::MetaUrl(mediatype, priority), String::new()));
                            }
                            b"pieces" => {
                                let length = xml_attr_value(&element, b"length")?
                                    .and_then(|v| v.trim().parse::<u64>().ok());
                                let r#type = xml_attr_value(&element, b"type")?;
                                pieces = Some(ParsedPieces { length, r#type, hashes: Vec::new() });
                            }
                            _ => nested_depth += 1,
                        }
                    } else {
                        nested_depth += 1;
                    }
                } else if !saw_file && current_file.is_none() && name == b"file" {
                    saw_file = true;
                    let file_name = xml_attr_value(&element, b"name")?.unwrap_or_default();
                    current_file = Some(ParsedFile {
                        name: file_name,
                        size: None,
                        hashes: Vec::new(),
                        urls: Vec::new(),
                        metaurls: Vec::new(),
                        pieces: None,
                    });
                    in_first_file = true;
                    nested_depth = 0;
                }
            }
            Event::Empty(element) => {
                if !saw_root {
                    if element.local_name().as_ref() != b"metalink" {
                        return Err("Failed to parse Metalink: root element is not metalink".to_string());
                    }
                    validate_root_namespace(&element)?;
                    saw_root = true;
                    continue;
                }
                let local = element.local_name();
                let name = local.as_ref();
                if !saw_file && !in_first_file && current_file.is_none() && name == b"file" {
                    saw_file = true;
                    let file_name = xml_attr_value(&element, b"name")?.unwrap_or_default();
                    files.push(ParsedFile {
                        name: file_name,
                        size: None,
                        hashes: Vec::new(),
                        urls: Vec::new(),
                        metaurls: Vec::new(),
                        pieces: None,
                    });
                } else if in_first_file && nested_depth == 0 && pieces.is_none() && field.is_none() && name == b"pieces" {
                    // 空的 <pieces .../>：保留元信息，无分片哈希
                    let length = xml_attr_value(&element, b"length")?
                        .and_then(|v| v.trim().parse::<u64>().ok());
                    let r#type = xml_attr_value(&element, b"type")?;
                    if let Some(file) = current_file.as_mut() {
                        file.pieces = Some(ParsedPieces { length, r#type, hashes: Vec::new() });
                    }
                }
            }
            Event::End(element) => {
                open_elements = open_elements.saturating_sub(1);
                depth = depth.saturating_sub(1);
                if !in_first_file {
                    continue;
                }
                let local = element.local_name();
                let name = local.as_ref();
                if pieces.is_some() && nested_depth == 0 {
                    if in_piece_hash && name == b"hash" {
                        in_piece_hash = false;
                        let value = piece_hash_buf.trim().to_string();
                        piece_hash_buf.clear();
                        if !value.is_empty() {
                            validate_hash_value(&value)?;
                            if let Some(p) = pieces.as_mut() {
                                if p.hashes.len() >= MAX_PIECES_HASHES {
                                    return Err("Failed to parse Metalink: too many piece hashes".to_string());
                                }
                                p.hashes.push(value);
                            }
                        }
                    } else if name == b"pieces" {
                        if in_piece_hash {
                            return Err("Failed to parse Metalink: unexpected end of pieces".to_string());
                        }
                        if let Some(file) = current_file.as_mut() {
                            if file.pieces.is_some() {
                                return Err("Failed to parse Metalink: duplicate pieces element".to_string());
                            }
                            file.pieces = pieces.take();
                        }
                    } else {
                        nested_depth = nested_depth.saturating_sub(1);
                    }
                } else if nested_depth == 0 && field.is_some() {
                    if let Some((kind, text)) = field.take() {
                        if let Some(file) = current_file.as_mut() {
                            match kind {
                                FieldKind::Size => {
                                    let trimmed = text.trim();
                                    if !trimmed.is_empty() {
                                        let size = trimmed.parse::<u64>().map_err(|_| {
                                            format!("Failed to parse Metalink size: '{}'", trimmed)
                                        })?;
                                        file.size = Some(size);
                                    }
                                }
                                FieldKind::Hash(hash_type) => {
                                    let value = text.trim().to_string();
                                    if !value.is_empty() {
                                        validate_hash_value(&value)?;
                                        if file.hashes.len() >= MAX_HASHES_PER_FILE {
                                            return Err("Failed to parse Metalink: too many hashes".to_string());
                                        }
                                        file.hashes.push(ParsedHash { r#type: hash_type, value });
                                    }
                                }
                                FieldKind::Url(priority) => {
                                    let value = text.trim().to_string();
                                    if value.len() > MAX_VALUE_LEN {
                                        return Err("Failed to parse Metalink: URL too long".to_string());
                                    }
                                    if !value.is_empty() {
                                        if file.urls.len() >= MAX_URLS_PER_FILE {
                                            return Err("Failed to parse Metalink: too many URLs".to_string());
                                        }
                                        file.urls.push(ParsedUrl { priority, value });
                                    }
                                }
                                FieldKind::MetaUrl(mediatype, priority) => {
                                    let value = text.trim().to_string();
                                    if value.len() > MAX_VALUE_LEN {
                                        return Err("Failed to parse Metalink: metaurl too long".to_string());
                                    }
                                    if !value.is_empty() {
                                        if file.metaurls.len() >= MAX_METAURLS_PER_FILE {
                                            return Err("Failed to parse Metalink: too many metaurls".to_string());
                                        }
                                        file.metaurls.push(ParsedMetaUrl { mediatype, priority, value });
                                    }
                                }
                            }
                        }
                    }
                } else if name == b"file" && nested_depth == 0 {
                    if let Some(file) = current_file.take() {
                        files.push(file);
                    }
                    in_first_file = false;
                } else {
                    nested_depth = nested_depth.saturating_sub(1);
                }
            }
            Event::Text(text) => {
                if let Some((_, buf)) = field.as_mut() {
                    if buf.len() > MAX_VALUE_LEN * 2 {
                        return Err("Failed to parse Metalink: element text too long".to_string());
                    }
                    let decoded = text
                        .decode()
                        .map_err(|e| format!("Failed to parse Metalink text: {}", e))?;
                    buf.push_str(&decoded);
                } else if pieces.is_some() && in_piece_hash {
                    if piece_hash_buf.len() > MAX_HASH_VALUE_LEN * 2 {
                        return Err("Failed to parse Metalink: piece hash too long".to_string());
                    }
                    let decoded = text
                        .decode()
                        .map_err(|e| format!("Failed to parse Metalink text: {}", e))?;
                    piece_hash_buf.push_str(&decoded);
                }
            }
            Event::CData(data) => {
                if let Some((_, buf)) = field.as_mut() {
                    if buf.len() > MAX_VALUE_LEN * 2 {
                        return Err("Failed to parse Metalink: element text too long".to_string());
                    }
                    let decoded = data
                        .decode()
                        .map_err(|e| format!("Failed to parse Metalink text: {}", e))?;
                    buf.push_str(&decoded);
                } else if pieces.is_some() && in_piece_hash {
                    let decoded = data
                        .decode()
                        .map_err(|e| format!("Failed to parse Metalink text: {}", e))?;
                    piece_hash_buf.push_str(&decoded);
                }
            }
            Event::GeneralRef(reference) => {
                let raw = reference
                    .decode()
                    .map_err(|e| format!("Failed to parse Metalink entity: {}", e))?;
                let resolved = if let Some(ch) = reference
                    .resolve_char_ref()
                    .map_err(|e| format!("Failed to parse Metalink entity: {}", e))?
                {
                    Some(ch.to_string())
                } else {
                    quick_xml::escape::resolve_predefined_entity(&raw).map(|s| s.to_string())
                };
                let Some(replacement) = resolved else {
                    return Err(format!("Failed to parse Metalink: unknown entity &{};", raw));
                };
                if let Some((_, buf)) = field.as_mut() {
                    buf.push_str(&replacement);
                } else if pieces.is_some() && in_piece_hash {
                    piece_hash_buf.push_str(&replacement);
                }
            }
            Event::DocType(_) => {
                return Err("Failed to parse Metalink: DTD/DOCTYPE declarations are not allowed".to_string());
            }
            Event::Eof => {
                if open_elements != 0 || in_first_file {
                    return Err("Failed to parse Metalink: unexpected end of document".to_string());
                }
                break;
            }
            _ => {}
        }
    }

    if !saw_root {
        return Err("Failed to parse Metalink: empty document".to_string());
    }
    Ok(files)
}

/// Metalink Downloader
/// Supports Metalink 4.0 (.metalink / .meta4) format
/// Parses XML file to extract mirror URL list, selects best mirror for HTTP download
pub struct MetalinkDownloader {
    base: BaseDownloader,
    monitor: Arc<PerformanceMonitor>,
}

/// 最小 SHA-1 实现（Metalink 旧式校验和常见 `type="sha1"`，避免引入额外依赖）
struct Sha1 {
    h: [u32; 5],
    len_bits: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha1 {
    fn new() -> Self {
        Sha1 {
            h: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            len_bits: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    fn process_block(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self.len_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            let take = need.min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.process_block(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.process_block(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 20] {
        let bits = self.len_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            self.process_block(&block);
            self.buf = [0u8; 64];
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bits.to_be_bytes());
        let block = self.buf;
        self.process_block(&block);
        let mut out = [0u8; 20];
        for (i, h) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&h.to_be_bytes());
        }
        out
    }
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
        hashes: &[ParsedHash],
        md5_hex: &str,
        sha1_hex: &str,
        sha256_hex: &str,
        sha512_hex: &str,
    ) -> bool {
        let mut saw_supported = false;
        for hash in hashes {
            let hash_type = hash.r#type.as_deref().unwrap_or("").trim().to_lowercase();
            let expected = hash.value.trim().to_lowercase();
            let actual = match hash_type.as_str() {
                "md5" => Some(md5_hex),
                "sha-1" | "sha1" => Some(sha1_hex),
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
        let overwrite_policy = config.read().await.overwrite_policy;
        check_target_for_write(&save_path, overwrite_policy)?;

        eprintln!("Metalink download: {}", url);

        let proxy = super::http_downloader::current_proxy(&config).await;
        let client = super::http_downloader::get_client_for_config(&config, proxy.as_deref()).await?;

        // 1. Get .metalink / .meta4 file content
        let meta_headers = super::http_downloader::build_request_headers(&config, task, None).await?;
        let meta_response = tokio::select! {
            _ = token.cancelled() => return Err("cancelled".into()),
            res = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                super::http_downloader::send_request_with_redirects(
                    &client,
                    http::Method::GET,
                    url,
                    meta_headers,
                    &token,
                    &config,
                ),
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

        // 2. Parse Metalink XML（本地最小解析器，避免引入未维护的 chrono 依赖）
        let metalink_files = parse_metalink_xml(&xml_text)?;

        if metalink_files.is_empty() {
            return Err("No file entries found in Metalink file".into());
        }

        // 3. Get first file entry (usually only one)
        let file_entry = &metalink_files[0];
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
            // 兼容仅提供 HTTP(S) metaurl 的 Metalink（mediatype 为空/http/https）
            mirror_urls = file_entry.metaurls.iter()
                .filter_map(|m| {
                    let mediatype = m.mediatype.as_deref().unwrap_or("").trim().to_ascii_lowercase();
                    if !(mediatype.is_empty() || matches!(mediatype.as_str(), "http" | "https")) {
                        return None;
                    }
                    let url_str = m.value.trim().to_string();
                    let parsed = url::Url::parse(&url_str).ok()?;
                    if !matches!(parsed.scheme(), "http" | "https")
                        || parsed.host_str().map(|h| h.is_empty()).unwrap_or(true)
                    {
                        return None;
                    }
                    Some((m.priority.unwrap_or(999999), url_str))
                })
                .collect();
            mirror_urls.sort_by_key(|(priority, _)| *priority);
        }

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
                res = super::http_downloader::send_request_with_redirects(
                    &client,
                    http::Method::GET,
                    mirror_url,
                    headers,
                    &token,
                    &config,
                ) => res,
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

            let mut staged = match StagedFile::create(&save_path, expected_size, overwrite_policy).await {
                Ok(f) => f,
                Err(e) => return Err(e),
            };

            let mut stream = response.bytes_stream();
            let mut downloaded: i64 = 0;
            let mut md5_ctx = md5::Context::new();
            let mut sha1_ctx = Sha1::new();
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
                        if let Err(e) = staged.file_mut().write_all(&bytes).await {
                            stream_error = Some(format!("Write failed: {}", e));
                            break;
                        }
                        downloaded += bytes.len() as i64;
                        md5_ctx.consume(&bytes);
                        sha1_ctx.update(&bytes);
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
                continue;
            }

            if let Some(expected) = expected_size {
                if downloaded != expected {
                    last_error = Some(format!("Metalink size mismatch: expected {}, got {}", expected, downloaded));
                    eprintln!("{}", last_error.as_ref().unwrap());
                    continue;
                }
            }

            let md5_bytes: [u8; 16] = md5_ctx.finalize().into();
            let md5_hex = hex::encode(md5_bytes);
            let sha1_hex = hex::encode(sha1_ctx.finalize());
            let sha256_hex = hex::encode(sha256.finalize());
            let sha512_hex = hex::encode(sha512.finalize());
            if !Self::verify_hashes(&file_entry.hashes, &md5_hex, &sha1_hex, &sha256_hex, &sha512_hex) {
                last_error = Some(format!("Metalink hash mismatch for mirror {}", mirror_url));
                eprintln!("{}", last_error.as_ref().unwrap());
                continue;
            }

            // 校验全部通过后再原子提交到最终路径
            staged.commit(overwrite_policy).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_metalink_xml_basic() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="a.bin">
    <size>1024</size>
    <hash type="sha-256">abcd</hash>
    <url priority="2">http://mirror2/a.bin?x=1&amp;y=2</url>
    <url priority="1">https://mirror1/a.bin</url>
    <piece length="16384" type="sha1"><hash>deadbeef</hash></piece>
  </file>
  <file name="b.bin"><size>2</size></file>
</metalink>"#;
        let files = parse_metalink_xml(xml).unwrap();
        assert_eq!(files.len(), 1, "只保留第一个 file 条目");
        let f = &files[0];
        assert_eq!(f.name, "a.bin");
        assert_eq!(f.size, Some(1024));
        assert_eq!(f.hashes.len(), 1, "piece 内部的 hash 不应混入 file.hashes");
        assert_eq!(f.hashes[0].r#type.as_deref(), Some("sha-256"));
        assert_eq!(f.hashes[0].value, "abcd");
        assert_eq!(f.urls.len(), 2);
        assert_eq!(f.urls[0].priority, Some(2));
        assert_eq!(f.urls[0].value, "http://mirror2/a.bin?x=1&y=2");
        assert_eq!(f.urls[1].priority, Some(1));
    }

    #[test]
    fn test_parse_metalink_xml_rejects_invalid() {
        assert!(parse_metalink_xml("").is_err());
        assert!(parse_metalink_xml("<html></html>").is_err());
        assert!(parse_metalink_xml("<metalink><file name=\"a\"><size>notnum</size></file></metalink>").is_err());
        assert!(parse_metalink_xml("<metalink><file><url>&bogus;</url></file></metalink>").is_err());
        assert!(parse_metalink_xml("<metalink><file>").is_err());
    }

    #[test]
    fn test_parse_real_world_meta4_fixture() {
        let xml = include_str!("../../test/fixtures/sample.meta4");
        let files = parse_metalink_xml(xml).unwrap();
        assert_eq!(files.len(), 1);
        let f = &files[0];
        assert_eq!(f.name, "ubuntu-24.04.1-desktop-amd64.iso");
        assert_eq!(f.size, Some(6_291_456));
        assert_eq!(f.hashes.len(), 2);
        assert_eq!(f.hashes[0].r#type.as_deref(), Some("sha-256"));
        assert_eq!(f.hashes[1].r#type.as_deref(), Some("md5"));
        assert_eq!(f.urls.len(), 2);
        assert_eq!(f.urls[0].priority, Some(1));
        assert_eq!(f.urls[1].priority, Some(2));
        assert_eq!(f.urls[1].value, "http://mirror2.example.net/files/ubuntu-24.04.1-desktop-amd64.iso?token=a&b=1");
        assert_eq!(f.metaurls.len(), 2);
        assert_eq!(f.metaurls[0].mediatype.as_deref(), Some("torrent"));
        assert_eq!(f.metaurls[0].priority, Some(3));
        assert!(f.metaurls[1].value.starts_with("magnet:?xt=urn:btih:"));
        let pieces = f.pieces.as_ref().expect("应解析 pieces");
        assert_eq!(pieces.length, Some(1_048_576));
        assert_eq!(pieces.r#type.as_deref(), Some("sha-256"));
        assert_eq!(pieces.hashes.len(), 6);
        assert_eq!(pieces.hashes[0], "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn test_parse_metalink_metaurl_and_pieces_compat() {
        // 历史命名空间 + CDATA + 空 pieces + 无 xmlns 的旧版元数据
        let xml = r#"<metalink xmlns="http://www.metalinker.org/">
          <file name="legacy.bin">
            <size><![CDATA[4096]]></size>
            <url priority="1"><![CDATA[https://mirror.example.com/legacy.bin]]></url>
            <metaurl mediatype="http" priority="2">https://mirror.example.com/alt/legacy.bin</metaurl>
            <pieces length="1024" type="sha1"/>
          </file>
        </metalink>"#;
        let files = parse_metalink_xml(xml).unwrap();
        assert_eq!(files[0].size, Some(4096));
        assert_eq!(files[0].urls[0].value, "https://mirror.example.com/legacy.bin");
        assert_eq!(files[0].metaurls[0].mediatype.as_deref(), Some("http"));
        let pieces = files[0].pieces.as_ref().unwrap();
        assert_eq!(pieces.length, Some(1024));
        assert_eq!(pieces.r#type.as_deref(), Some("sha1"));
        assert!(pieces.hashes.is_empty());

        // 带前缀的标准命名空间
        let prefixed = r#"<ml:metalink xmlns:ml="urn:ietf:params:xml:ns:metalink">
          <ml:file name="p.bin"><ml:size>1</ml:size></ml:file>
        </ml:metalink>"#;
        let files = parse_metalink_xml(prefixed).unwrap();
        assert_eq!(files[0].name, "p.bin");

        // 无命名空间旧文档兼容
        let legacy = r#"<metalink><file name="old.bin"><size>2</size></file></metalink>"#;
        assert_eq!(parse_metalink_xml(legacy).unwrap()[0].name, "old.bin");
    }

    #[test]
    fn test_parse_metalink_rejects_bad_namespace() {
        let bad_default = r#"<metalink xmlns="urn:example:evil"><file name="a.bin"/></metalink>"#;
        assert!(parse_metalink_xml(bad_default).is_err());
        let bad_prefix = r#"<ml:metalink xmlns:ml="urn:example:evil"><ml:file name="a.bin"/></ml:metalink>"#;
        assert!(parse_metalink_xml(bad_prefix).is_err());
        let undeclared = r#"<ml:metalink><ml:file name="a.bin"/></ml:metalink>"#;
        assert!(parse_metalink_xml(undeclared).is_err());
    }

    #[test]
    fn test_parse_metalink_rejects_oversized_xml() {
        let mut xml = String::from("<metalink><file name=\"a.bin\"><size>1</size></file><!--");
        xml.push_str(&"A".repeat(MAX_METALINK_XML_BYTES));
        xml.push_str("--></metalink>");
        let err = parse_metalink_xml(&xml).unwrap_err();
        assert!(err.to_lowercase().contains("too large"), "{}", err);
    }

    #[test]
    fn test_parse_metalink_rejects_deep_nesting() {
        let depth = MAX_METALINK_XML_DEPTH + 5;
        let mut xml = String::from("<metalink><file name=\"deep.bin\">");
        for _ in 0..depth {
            xml.push_str("<group>");
        }
        xml.push_str("<size>1</size>");
        for _ in 0..depth {
            xml.push_str("</group>");
        }
        xml.push_str("</file></metalink>");
        let err = parse_metalink_xml(&xml).unwrap_err();
        assert!(err.to_lowercase().contains("depth"), "{}", err);
    }

    #[test]
    fn test_parse_metalink_rejects_doctype_and_unknown_entities() {
        let dtd = r#"<!DOCTYPE metalink [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>
<metalink><file name="a.bin"><size>1</size></file></metalink>"#;
        assert!(parse_metalink_xml(dtd).is_err());
        // 未知实体即便在非字段文本中也应拒绝
        assert!(parse_metalink_xml("<metalink><file name=\"a.bin\"><size>1</size>&xxe;</file></metalink>").is_err());
    }

    #[test]
    fn test_sha1_matches_known_vectors_and_metalink_verify() {
        let mut ctx = Sha1::new();
        ctx.update(b"abc");
        assert_eq!(hex::encode(ctx.finalize()), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let mut ctx = Sha1::new();
        ctx.update(&b"a".repeat(1000));
        // 1000 * 'a' 的 SHA-1 已知值
        assert_eq!(hex::encode(ctx.finalize()), "291e9a6c66994949b57ba5e650361e98fc36b1ba");

        let hashes = vec![ParsedHash {
            r#type: Some("sha1".to_string()),
            value: "A9993E364706816ABA3E25717850C26C9CD0D89D".to_string(),
        }];
        assert!(MetalinkDownloader::verify_hashes(
            &hashes,
            "unused-md5",
            "a9993e364706816aba3e25717850c26c9cd0d89d",
            "unused-sha256",
            "unused-sha512",
        ));
        let bad = vec![ParsedHash {
            r#type: Some("sha-1".to_string()),
            value: "0000000000000000000000000000000000000000".to_string(),
        }];
        assert!(!MetalinkDownloader::verify_hashes(
            &bad, "x", "a9993e364706816aba3e25717850c26c9cd0d89d", "y", "z",
        ));
    }

    #[test]
    fn test_parse_metalink_rejects_abusive_values() {
        // 非法 hash 字符或超长 hash
        assert!(parse_metalink_xml(
            "<metalink><file name=\"a.bin\"><hash type=\"sha-256\">not a hash!</hash></file></metalink>"
        ).is_err());
        let long_hash = "a".repeat(MAX_HASH_VALUE_LEN + 1);
        let xml = format!("<metalink><file name=\"a.bin\"><hash type=\"sha-256\">{}</hash></file></metalink>", long_hash);
        assert!(parse_metalink_xml(&xml).is_err());
        // 过多镜像 URL
        let mut xml = String::from("<metalink><file name=\"a.bin\">");
        for i in 0..(MAX_URLS_PER_FILE + 1) {
            xml.push_str(&format!("<url priority=\"1\">https://m.example.com/{}</url>", i));
        }
        xml.push_str("</file></metalink>");
        assert!(parse_metalink_xml(&xml).is_err());
    }
}
