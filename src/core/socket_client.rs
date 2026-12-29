#![cfg(feature = "socket")]

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use super::downloader::{DownloadConfig, Event, EventType, HostPolicy};

const SOCKET_SEND_QUEUE_SIZE: usize = 1024;

fn spawn_handle() -> tokio::runtime::Handle {
    tokio::runtime::Handle::try_current()
        .unwrap_or_else(|_| super::export::runtime_handle())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressMessageS {
    #[serde(rename = "Type")]
    pub msg_type: String,
    #[serde(rename = "Msg")]
    pub msg: String,
}

pub struct SocketClient {
    address: String,
    config: Arc<RwLock<DownloadConfig>>,
    connection: Arc<tokio::sync::Mutex<Option<tokio::net::TcpStream>>>,
    connected: Arc<AtomicBool>,
    send_queue: tokio::sync::broadcast::Sender<Vec<u8>>,
    done: Arc<AtomicBool>,
    close_once: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
}

impl SocketClient {
    pub fn new(address: String, config: Arc<RwLock<DownloadConfig>>) -> Self {
        SocketClient {
            address,
            config,
            connection: Arc::new(Mutex::new(None)),
            connected: Arc::new(AtomicBool::new(false)),
            send_queue: tokio::sync::broadcast::channel(SOCKET_SEND_QUEUE_SIZE).0,
            done: Arc::new(AtomicBool::new(false)),
            close_once: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 显式启动回调连接与写循环（由下载器在启动时调用，确保主机策略已生效）
    pub fn start(&self) {
        if self.address.is_empty() || self.started.swap(true, Ordering::SeqCst) {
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

    /// 解析 socket 目标为 (host, port)，兼容 `host:port` 与 `http(s)://host:port/path` 形式
    fn parse_target(raw: &str) -> Option<(String, u16)> {
        let raw = raw.trim();
        if raw.is_empty() || raw.len() > 2048 || raw.chars().any(|c| c.is_control()) {
            return None;
        }
        if raw.contains("://") {
            let url = url::Url::parse(raw).ok()?;
            // Socket 回调使用明文 TCP+JSON 行协议；拒绝 https/wss 以免误以为存在 TLS 加密
            match url.scheme() {
                "http" | "ws" => {}
                "https" | "wss" => {
                    eprintln!("Socket 回调不支持 TLS scheme '{}'，请使用 ws/wss WebSocket 回调", url.scheme());
                    return None;
                }
                _ => return None,
            }
            let host = url.host_str()?;
            if host.is_empty() {
                return None;
            }
            let port = url.port().unwrap_or(80);
            if port == 0 {
                return None;
            }
            return Some((host.to_string(), port));
        }
        if let Ok(sock_addr) = raw.parse::<std::net::SocketAddr>() {
            if sock_addr.port() == 0 {
                return None;
            }
            return Some((sock_addr.ip().to_string(), sock_addr.port()));
        }
        let (host, port_str) = raw.rsplit_once(':')?;
        if host.is_empty() || host.contains(':') || host.chars().any(|c| c.is_whitespace()) {
            return None;
        }
        let port: u16 = port_str.parse().ok()?;
        if port == 0 {
            return None;
        }
        Some((host.to_string(), port))
    }

    /// 解析并展示规范化的 socket 目标地址
    #[cfg(test)]
    fn parse_address(raw: &str) -> Option<String> {
        let (host, port) = Self::parse_target(raw)?;
        Some(format!("{}:{}", host, port))
    }

    /// 校验 socket 目标地址，返回经过主机策略检查的可连接地址列表
    async fn resolve_target(raw: &str, policy: &HostPolicy) -> Result<Vec<std::net::SocketAddr>, String> {
        let (host, port) = Self::parse_target(raw)
            .ok_or_else(|| "无效的 Socket 回调地址或 scheme".to_string())?;
        policy.resolve_checked(&host, port).await
    }

    async fn connect(&self) {
        if self.address.is_empty() {
            return;
        }

        let Some((host, port)) = Self::parse_target(&self.address) else {
            eprintln!("Socket连接失败: 无效地址 {}", self.address);
            return;
        };

        let policy = self.config.read().await.host_policy.clone();
        let addrs = match Self::resolve_target(&self.address, &policy).await {
            Ok(addrs) => addrs,
            Err(e) => {
                eprintln!("Socket 回调地址被拒绝: {} ({})", self.address, e);
                return;
            }
        };

        let connect_res = tokio::time::timeout(Duration::from_secs(10), async {
            let mut last_err: Option<std::io::Error> = None;
            for addr in &addrs {
                match tokio::net::TcpStream::connect(addr).await {
                    Ok(conn) => return Ok(conn),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no address")))
        }).await;

        match connect_res {
            Ok(Ok(conn)) => {
                let mut connection = self.connection.lock().await;
                *connection = Some(conn);
                self.connected.store(true, Ordering::SeqCst);
            }
            Ok(Err(e)) => {
                eprintln!("Socket connection failed: {:?}", e);
            }
            Err(_) => {
                eprintln!("Socket connection timed out: {}:{}", host, port);
            }
        }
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
        connection: &Arc<Mutex<Option<tokio::net::TcpStream>>>,
        connected: &Arc<AtomicBool>,
        payload: Vec<u8>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !connected.load(Ordering::SeqCst) {
            return Err("socket not connected".into());
        }
        let mut conn_guard = connection.lock().await;
        let conn = conn_guard.as_mut().ok_or("socket not connected")?;

        tokio::time::timeout(Duration::from_secs(3), conn.write_all(&payload))
            .await
            .map_err(|_| "socket write timeout")??;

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
                eprintln!("Failed to serialize extra data: {:?}", e);
                return;
            }
        };

        let message = ProgressMessageS {
            msg_type: format!("{:?}", event.event_type),
            msg: data_bytes,
        };

        let json_data = match serde_json::to_string(&message) {
            Ok(data) => data,
            Err(e) => {
                eprintln!("Failed to serialize message: {:?}", e);
                return;
            }
        };

        let json_data = format!("{}\n", json_data).into_bytes();

        if event.event_type == EventType::Update {
            let _ = self.send_queue.send(json_data);
            return;
        }

        if self.send_queue.send(json_data).is_err() {
            eprintln!("Socket send queue blocked, dropping non-progress message");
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
            if let Some(conn) = guard.take() {
                let mut conn = conn;
                let _ = conn.shutdown().await;
            }
        });
    }
}

impl Clone for SocketClient {
    fn clone(&self) -> Self {
        SocketClient {
            address: self.address.clone(),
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
    fn test_parse_address_valid() {
        assert_eq!(SocketClient::parse_address("127.0.0.1:9000").as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(SocketClient::parse_address("http://127.0.0.1:9000/cb").as_deref(), Some("127.0.0.1:9000"));
        assert_eq!(SocketClient::parse_address("ws://example.com/cb").as_deref(), Some("example.com:80"));
        assert!(SocketClient::parse_address("https://example.com/cb").is_none());
        assert_eq!(SocketClient::parse_address("localhost:8080").as_deref(), Some("localhost:8080"));
    }

    #[test]
    fn test_parse_address_rejects_invalid() {
        assert!(SocketClient::parse_address("").is_none());
        assert!(SocketClient::parse_address("file:///etc/passwd").is_none());
        assert!(SocketClient::parse_address("gopher://example.com:70").is_none());
        assert!(SocketClient::parse_address("host:notaport").is_none());
        assert!(SocketClient::parse_address("host:0").is_none());
        assert!(SocketClient::parse_address("host:99999").is_none());
        assert!(SocketClient::parse_address("no-port").is_none());
        assert!(SocketClient::parse_address("host:80\r\nextra").is_none());
    }

    #[tokio::test]
    async fn test_socket_callback_applies_host_policy() {
        // 白名单：未授权主机被拒绝
        let allow_policy = HostPolicy::from_allowlist(vec!["127.0.0.1".to_string()]).unwrap();
        assert!(SocketClient::resolve_target("127.0.0.1:9000", &allow_policy).await.is_ok());
        assert!(SocketClient::resolve_target("127.0.0.2:9000", &allow_policy).await.is_err());

        // 私网封禁：环回/localhost/私网被拒绝，公网 IP 字面量通过
        let private_policy = HostPolicy { allowlist: vec![], block_private: true };
        for target in ["127.0.0.1:9000", "localhost:9000", "10.0.0.5:9000", "[::1]:9000"] {
            assert!(
                SocketClient::resolve_target(target, &private_policy).await.is_err(),
                "私网 Socket 回调目标应被拒绝: {}",
                target
            );
        }
        assert!(SocketClient::resolve_target("93.184.216.34:9000", &private_policy).await.is_ok());

        // scheme 校验：https/wss/file 等被拒绝
        for target in ["https://example.com/cb", "wss://example.com/cb", "file:///etc/passwd"] {
            assert!(
                SocketClient::resolve_target(target, &HostPolicy::default()).await.is_err(),
                "非法 scheme 应被拒绝: {}",
                target
            );
        }
    }
}
