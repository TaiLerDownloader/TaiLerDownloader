#![cfg(feature = "websocket")]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::protocol::Message};
use futures::sink::SinkExt;
use serde::{Deserialize, Serialize};
use super::downloader::{DownloadConfig, Event, EventType, HostPolicy};

const WS_SEND_QUEUE_SIZE: usize = 1024;

type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn spawn_handle() -> tokio::runtime::Handle {
    tokio::runtime::Handle::try_current()
        .unwrap_or_else(|_| super::export::runtime_handle())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressMessageWs {
    #[serde(rename = "Type")]
    pub msg_type: String,
    #[serde(rename = "Msg")]
    pub msg: String,
}

pub struct WebSocketClient {
    url: String,
    config: Arc<RwLock<DownloadConfig>>,
    connection: Arc<tokio::sync::Mutex<Option<WsStream>>>,
    connected: Arc<AtomicBool>,
    send_queue: tokio::sync::broadcast::Sender<Vec<u8>>,
    done: Arc<AtomicBool>,
    close_once: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
}

impl WebSocketClient {
    pub fn new(url: String, config: Arc<RwLock<DownloadConfig>>) -> Self {
        WebSocketClient {
            url,
            config,
            connection: Arc::new(Mutex::new(None)),
            connected: Arc::new(AtomicBool::new(false)),
            send_queue: tokio::sync::broadcast::channel(WS_SEND_QUEUE_SIZE).0,
            done: Arc::new(AtomicBool::new(false)),
            close_once: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 显式启动回调连接与写循环（由下载器在启动时调用，确保主机策略已生效）
    pub fn start(&self) {
        if self.url.is_empty() || self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        let handle = spawn_handle();
        let connect_client = self.clone();
        handle.spawn(async move {
            connect_client.connect().await;
        });
        self.start_write_loop(&handle);
    }

    /// 校验并规范化 WebSocket 回调地址，同时应用主机白名单/私网封禁策略
    async fn resolve_websocket_url(raw: &str, policy: &HostPolicy) -> Result<String, String> {
        let ws_url = Self::normalize_websocket_url(raw);
        if ws_url.is_empty() {
            return Err("WebSocket 回调地址无效或 scheme 不被允许".to_string());
        }
        let parsed = url::Url::parse(&ws_url)
            .map_err(|e| format!("WebSocket 回调地址解析失败: {}", e))?;
        policy.validate_url(&parsed).await?;
        Ok(ws_url)
    }

    async fn connect(&self) {
        if self.url.is_empty() {
            return;
        }

        let policy = self.config.read().await.host_policy.clone();
        let ws_url = match Self::resolve_websocket_url(&self.url, &policy).await {
            Ok(u) => u,
            Err(e) => {
                eprintln!("WebSocket 回调地址被拒绝: {} ({})", self.url, e);
                return;
            }
        };

        match tokio::time::timeout(Duration::from_secs(10), connect_async(&ws_url)).await {
            Ok(Ok((ws_stream, _))) => {
                let mut connection = self.connection.lock().await;
                *connection = Some(ws_stream);
                self.connected.store(true, Ordering::SeqCst);
            }
            Ok(Err(e)) => {
                eprintln!("WebSocket连接失败: {:?}", e);
            }
            Err(_) => {
                eprintln!("WebSocket连接超时: {}", ws_url);
            }
        }
    }

    fn normalize_websocket_url(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(|c| c.is_control()) {
            return String::new();
        }

        let ws_url = if let Some(rest) = trimmed.strip_prefix("http://") {
            format!("ws://{}", rest)
        } else if let Some(rest) = trimmed.strip_prefix("https://") {
            format!("wss://{}", rest)
        } else {
            trimmed.to_string()
        };

        // 仅允许 ws/wss 且必须包含主机名，拒绝 file:// 等危险 scheme
        let parsed = match url::Url::parse(&ws_url) {
            Ok(u) => u,
            Err(_) => return String::new(),
        };
        if !matches!(parsed.scheme(), "ws" | "wss") {
            return String::new();
        }
        if parsed.host_str().map(|h| h.is_empty()).unwrap_or(true) {
            return String::new();
        }

        let mut ws_url = ws_url;
        if !ws_url.ends_with('/') {
            ws_url.push('/');
        }

        format!("{}websocket", ws_url)
    }

    fn start_write_loop(&self, handle: &tokio::runtime::Handle) {
        let send_queue = self.send_queue.clone();
        let connection = self.connection.clone();
        let connected = self.connected.clone();
        let done = self.done.clone();

        handle.spawn(async move {
            let mut receiver = send_queue.subscribe();

            loop {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {
                        if done.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    result = receiver.recv() => {
                        match result {
                            Ok(payload) => {
                                if done.load(Ordering::SeqCst) {
                                    break;
                                }
                                if let Err(e) = Self::write_raw(&connection, &connected, payload).await {
                                    eprintln!("Write failed: {:?}", e);
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                }
            }
        });
    }

    async fn write_raw(
        connection: &Arc<Mutex<Option<WsStream>>>,
        connected: &Arc<AtomicBool>,
        payload: Vec<u8>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !connected.load(Ordering::SeqCst) {
            return Err("websocket not connected".into());
        }
        let mut conn_guard = connection.lock().await;
        let conn = conn_guard.as_mut().ok_or("websocket not connected")?;

        let message = Message::Text(String::from_utf8(payload)?.into());
        tokio::time::timeout(Duration::from_secs(10), conn.send(message))
            .await
            .map_err(|_| "websocket write timeout")??;

        Ok(())
    }

    pub async fn send_message(&self, event: Event, data: HashMap<String, serde_json::Value>) {
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        if !self.connected.load(Ordering::SeqCst) {
            return;
        }

        let data_bytes = match serde_json::to_string(&data) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("序列化额外数据失败: {:?}", e);
                return;
            }
        };

        let message = ProgressMessageWs {
            msg_type: format!("{:?}", event.event_type),
            msg: data_bytes,
        };

        let json_data = match serde_json::to_string(&message) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("序列化消息失败: {:?}", e);
                return;
            }
        };

        let json_data = json_data.into_bytes();

        if event.event_type == EventType::Update {
            let _ = self.send_queue.send(json_data);
            return;
        }

        if self.send_queue.send(json_data).is_err() {
            eprintln!("WebSocket发送队列阻塞，丢弃非进度消息");
        }
    }

    pub fn close(&self) {
        if self.close_once.swap(true, Ordering::SeqCst) {
            return;
        }
        self.done.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);

        let connection = self.connection.clone();
        let handle = spawn_handle();
        handle.spawn(async move {
            let mut guard = connection.lock().await;
            if let Some(mut conn) = guard.take() {
                let _ = conn.close(None).await;
            }
        });
    }
}

impl Clone for WebSocketClient {
    fn clone(&self) -> Self {
        WebSocketClient {
            url: self.url.clone(),
            config: self.config.clone(),
            connection: self.connection.clone(),
            connected: self.connected.clone(),
            send_queue: self.send_queue.clone(),
            done: self.done.clone(),
            close_once: self.close_once.clone(),
            started: self.started.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_websocket_url_valid() {
        assert_eq!(WebSocketClient::normalize_websocket_url("ws://127.0.0.1:9000"), "ws://127.0.0.1:9000/websocket");
        assert_eq!(WebSocketClient::normalize_websocket_url("https://example.com/cb"), "wss://example.com/cb/websocket");
        assert_eq!(WebSocketClient::normalize_websocket_url(" http://example.com "), "ws://example.com/websocket");
    }

    #[test]
    fn test_normalize_websocket_url_rejects_dangerous_schemes() {
        assert!(WebSocketClient::normalize_websocket_url("").is_empty());
        assert!(WebSocketClient::normalize_websocket_url("file:///etc/passwd").is_empty());
        assert!(WebSocketClient::normalize_websocket_url("gopher://example.com/x").is_empty());
        assert!(WebSocketClient::normalize_websocket_url("ws://").is_empty());
        assert!(WebSocketClient::normalize_websocket_url("ws://example.com/a\r\nb").is_empty());
    }

    #[tokio::test]
    async fn test_websocket_callback_applies_host_policy() {
        // 白名单：不在列表中的主机被拒绝，允许的子域通过
        let allow_policy = HostPolicy::from_allowlist(vec!["*.cb.example.com".to_string()]).unwrap();
        assert!(WebSocketClient::resolve_websocket_url("wss://a.cb.example.com/hook", &allow_policy).await.is_ok());
        assert!(WebSocketClient::resolve_websocket_url("wss://evil.example.com/hook", &allow_policy).await.is_err());

        // 私网封禁：环回/私网 IP 与 localhost 被拒绝
        let private_policy = HostPolicy { allowlist: vec![], block_private: true };
        for url in [
            "ws://127.0.0.1:9000",
            "ws://localhost:9000",
            "wss://10.0.0.5/cb",
            "ws://[::1]:9000",
        ] {
            assert!(
                WebSocketClient::resolve_websocket_url(url, &private_policy).await.is_err(),
                "私网回调地址应被拒绝: {}",
                url
            );
        }
        assert!(WebSocketClient::resolve_websocket_url("wss://93.184.216.34/cb", &private_policy).await.is_ok());

        // scheme 校验：非 ws/wss（且不可转换为 ws/wss）一律拒绝
        for url in ["file:///etc/passwd", "gopher://example.com/x", "ftp://example.com/cb"] {
            assert!(
                WebSocketClient::resolve_websocket_url(url, &HostPolicy::default()).await.is_err(),
                "非法 scheme 应被拒绝: {}",
                url
            );
        }
    }
}
