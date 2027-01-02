#![cfg(feature = "websocket")]

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::{client_async_tls_with_config, tungstenite::protocol::Message};
use futures::sink::SinkExt;
use serde::{Deserialize, Serialize};
use super::downloader::{DownloadConfig, Event, EventType, HostPolicy};

/// 远程回调队列上限（非关键事件超限丢弃；关键事件始终排队）
const WS_SEND_QUEUE_SIZE: usize = 4096;
/// 重连退避上限
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn spawn_handle() -> tokio::runtime::Handle {
    tokio::runtime::Handle::try_current()
        .unwrap_or_else(|_| super::export::runtime_handle())
}

fn is_critical(event_type: &EventType) -> bool {
    matches!(
        event_type,
        EventType::Start | EventType::StartOne | EventType::End | EventType::EndOne | EventType::Err
    )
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
    /// 待发送队列（FIFO，支持建连前排队与失败重放；关键事件不丢）
    send_queue: Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>,
    notify: Arc<tokio::sync::Notify>,
    done: Arc<AtomicBool>,
    done_notify: Arc<tokio::sync::Notify>,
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
            send_queue: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            notify: Arc::new(tokio::sync::Notify::new()),
            done: Arc::new(AtomicBool::new(false)),
            done_notify: Arc::new(tokio::sync::Notify::new()),
            close_once: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 显式启动回调连接与发送循环（由下载器在启动时调用，确保主机策略已生效）
    pub fn start(&self) {
        if self.url.is_empty() || self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        let handle = spawn_handle();
        let client = self.clone();
        handle.spawn(async move {
            client.run_loop().await;
        });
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

    /// 建立单次连接（返回 permanent: 前缀表示策略拒绝，不应重试）
    async fn connect(&self) -> Result<WsStream, String> {
        let policy = self.config.read().await.host_policy.clone();
        let ws_url = match Self::resolve_websocket_url(&self.url, &policy).await {
            Ok(u) => u,
            Err(e) => return Err(format!("permanent:WebSocket 回调地址被拒绝: {} ({})", self.url, e)),
        };

        let parsed = url::Url::parse(&ws_url)
            .map_err(|e| format!("permanent:WebSocket URL 解析失败: {}", e))?;
        let host = match parsed.host_str() {
            Some(h) if !h.is_empty() => h.to_string(),
            _ => return Err("permanent:WebSocket 回调地址缺少主机".to_string()),
        };
        let port = parsed.port_or_known_default().unwrap_or(if parsed.scheme() == "wss" { 443 } else { 80 });
        // 固定解析结果并仅连接校验过的地址，消除预校验与建连之间的 TOCTOU
        let addrs = match policy.resolve_checked(&host, port).await {
            Ok(a) => a,
            Err(e) => return Err(format!("permanent:WebSocket 回调地址解析被拒绝: {} ({})", host, e)),
        };

        let connect_res: Result<WsStream, String> =
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut last_err: Option<String> = None;
                for addr in &addrs {
                    match tokio::net::TcpStream::connect(addr).await {
                        Ok(stream) => {
                            let _ = stream.set_nodelay(true);
                            match client_async_tls_with_config(ws_url.clone(), stream, None, None).await {
                                Ok((ws_stream, _)) => return Ok(ws_stream),
                                Err(e) => last_err = Some(e.to_string()),
                            }
                        }
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                Err(last_err.unwrap_or_else(|| "no address".to_string()))
            })
            .await
            .unwrap_or_else(|_| Err("websocket connect timeout".to_string()));

        connect_res
    }

    async fn sleep_or_done(&self, duration: Duration) {
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(duration) => {}
            _ = self.done_notify.notified() => {}
        }
    }

    /// 连接/发送主循环：建连前事件排队，连接就绪后按序重放；写失败保留当前消息并退避重连
    async fn run_loop(self) {
        let mut backoff = Duration::from_millis(200);
        loop {
            if self.done.load(Ordering::SeqCst) {
                break;
            }
            if !self.connected.load(Ordering::SeqCst) {
                let connect_result = tokio::select! {
                    res = self.connect() => res,
                    _ = self.done_notify.notified() => break,
                };
                match connect_result {
                    Ok(stream) => {
                        if self.done.load(Ordering::SeqCst) {
                            drop(stream);
                            break;
                        }
                        let mut guard = self.connection.lock().await;
                        if self.done.load(Ordering::SeqCst) {
                            drop(stream);
                            break;
                        }
                        *guard = Some(stream);
                        self.connected.store(true, Ordering::SeqCst);
                        backoff = Duration::from_millis(200);
                    }
                    Err(e) => {
                        if let Some(perm) = e.strip_prefix("permanent:") {
                            eprintln!("{}", perm);
                            break;
                        }
                        eprintln!("WebSocket连接失败: {}", e);
                        self.sleep_or_done(backoff).await;
                        backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                        continue;
                    }
                }
            }

            // 取下一个待发送消息；事件驱动等待（notify_one 保存许可避免丢失唤醒）
            let payload = loop {
                if self.done.load(Ordering::SeqCst) {
                    return;
                }
                let popped = {
                    let mut queue = self.send_queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.pop_front()
                };
                if let Some(p) = popped {
                    break p;
                }
                tokio::select! {
                    _ = self.notify.notified() => {}
                    _ = self.done_notify.notified() => {}
                }
            };

            if let Err(e) = Self::write_raw(&self.connection, &self.connected, payload.clone()).await {
                if self.done.load(Ordering::SeqCst) {
                    return;
                }
                eprintln!("WebSocket write failed, will reconnect: {:?}", e);
                // 放回队首保证顺序和关键事件不丢失
                {
                    let mut queue = self.send_queue.lock().unwrap_or_else(|e| e.into_inner());
                    queue.push_front(payload);
                }
                self.connected.store(false, Ordering::SeqCst);
                {
                    let mut guard = self.connection.lock().await;
                    *guard = None;
                }
                self.sleep_or_done(backoff).await;
                backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                continue;
            }
            backoff = Duration::from_millis(200);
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
        let mut parsed = match url::Url::parse(&ws_url) {
            Ok(u) => u,
            Err(_) => return String::new(),
        };
        if !matches!(parsed.scheme(), "ws" | "wss") {
            return String::new();
        }
        if parsed.host_str().map(|h| h.is_empty()).unwrap_or(true) {
            return String::new();
        }

        // 通过 Url 规范拼接 /websocket，保留 query/fragment（避免 ?query 被拼坏）
        let mut path = parsed.path().to_string();
        if !path.ends_with('/') {
            path.push('/');
        }
        path.push_str("websocket");
        parsed.set_path(&path);
        parsed.to_string()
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

        let critical = is_critical(&event.event_type);
        {
            let mut queue = self.send_queue.lock().unwrap_or_else(|e| e.into_inner());
            // 非关键事件（update/msg）在队列积压时丢弃；关键事件始终入队等待重放
            if !critical && queue.len() >= WS_SEND_QUEUE_SIZE {
                return;
            }
            queue.push_back(json_data.into_bytes());
        }
        // notify_one 会保存许可，避免发送与等待之间的唤醒丢失
        self.notify.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn queued_len(&self) -> usize {
        self.send_queue.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn close(&self) {
        if self.close_once.swap(true, Ordering::SeqCst) {
            return;
        }
        self.done.store(true, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
        self.done_notify.notify_one();
        self.notify.notify_one();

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
            notify: self.notify.clone(),
            done: self.done.clone(),
            done_notify: self.done_notify.clone(),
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
    fn test_normalize_websocket_url_preserves_query() {
        assert_eq!(
            WebSocketClient::normalize_websocket_url("wss://example.com/cb?token=abc&x=1"),
            "wss://example.com/cb/websocket?token=abc&x=1"
        );
        assert_eq!(
            WebSocketClient::normalize_websocket_url("ws://example.com?token=abc"),
            "ws://example.com/websocket?token=abc"
        );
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

        // scheme 校验：非 ws/wss（且不可转换为 ws/wss）的 scheme 一律拒绝
        for url in ["file:///etc/passwd", "gopher://example.com/x", "ftp://example.com/cb"] {
            assert!(
                WebSocketClient::resolve_websocket_url(url, &HostPolicy::default()).await.is_err(),
                "非法 scheme 应被拒绝: {}",
                url
            );
        }
    }

    fn ws_event(et: EventType) -> Event {
        Event { event_type: et, name: "t".to_string(), show_name: "s".to_string(), id: "1".to_string() }
    }

    #[tokio::test]
    async fn test_websocket_queues_before_connect_and_replays_in_order() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut msgs = Vec::new();
            while let Some(Ok(msg)) = futures::StreamExt::next(&mut ws).await {
                if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
                    msgs.push(t.to_string());
                    if msgs.len() >= 3 {
                        break;
                    }
                }
            }
            msgs
        });

        let task = super::super::downloader::DownloadTask {
            url: "http://127.0.0.1:1/x".to_string(),
            save_path: "/tmp/tld_ws_test.bin".to_string(),
            show_name: "s".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        let cfg = Arc::new(RwLock::new(DownloadConfig::new(
            vec![task], 1, 1, None, true, Some("127.0.0.1:1".to_string()), Some(false), "ua".to_string(), HashMap::new(),
        )));
        let client = WebSocketClient::new(format!("ws://127.0.0.1:{}/cb?token=abc", port), cfg);
        client.send_message(ws_event(EventType::Start), HashMap::new()).await;
        client.send_message(ws_event(EventType::Update), HashMap::new()).await;
        client.send_message(ws_event(EventType::End), HashMap::new()).await;
        assert_eq!(client.queued_len(), 3);
        client.start();
        let msgs = tokio::time::timeout(Duration::from_secs(8), server).await.unwrap().unwrap();
        assert!(msgs[0].contains("\"Type\":\"Start\""), "{:?}", msgs);
        assert!(msgs[1].contains("\"Type\":\"Update\""), "{:?}", msgs);
        assert!(msgs[2].contains("\"Type\":\"End\""), "{:?}", msgs);
        client.close();
    }

}
