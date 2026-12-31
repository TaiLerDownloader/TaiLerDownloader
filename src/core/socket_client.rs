#![cfg(feature = "socket")]

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use super::downloader::{DownloadConfig, Event, EventType, HostPolicy};

/// 远程回调队列上限（非关键事件超限丢弃；关键事件始终排队）
const SOCKET_SEND_QUEUE_SIZE: usize = 4096;
/// 重连退避上限
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);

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
    /// 待发送队列（FIFO，支持建连前排队与失败重放；关键事件不丢）
    send_queue: Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>,
    notify: Arc<tokio::sync::Notify>,
    done: Arc<AtomicBool>,
    done_notify: Arc<tokio::sync::Notify>,
    close_once: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    #[cfg(test)]
    fail_next_write: Arc<AtomicBool>,
}

impl SocketClient {
    pub fn new(address: String, config: Arc<RwLock<DownloadConfig>>) -> Self {
        SocketClient {
            address,
            config,
            connection: Arc::new(Mutex::new(None)),
            connected: Arc::new(AtomicBool::new(false)),
            send_queue: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            notify: Arc::new(tokio::sync::Notify::new()),
            done: Arc::new(AtomicBool::new(false)),
            done_notify: Arc::new(tokio::sync::Notify::new()),
            close_once: Arc::new(AtomicBool::new(false)),
            started: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            fail_next_write: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 显式启动回调连接与发送循环（由下载器在启动时调用，确保主机策略已生效）
    pub fn start(&self) {
        if self.address.is_empty() || self.started.swap(true, Ordering::SeqCst) {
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

    /// 建立单次连接（返回 permanent: 前缀表示策略拒绝，不应重试）
    async fn connect(&self) -> Result<tokio::net::TcpStream, String> {
        let Some((host, port)) = Self::parse_target(&self.address) else {
            return Err(format!("permanent:无效的 Socket 回调地址: {}", self.address));
        };
        let policy = self.config.read().await.host_policy.clone();
        let addrs = match Self::resolve_target(&self.address, &policy).await {
            Ok(addrs) => addrs,
            Err(e) => return Err(format!("permanent:Socket 回调地址被拒绝: {} ({})", self.address, e)),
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
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(e)) => Err(format!("Socket connection failed: {:?}", e)),
            Err(_) => Err(format!("Socket connection timed out: {}:{}", host, port)),
        }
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
                    Ok(conn) => {
                        // 建连期间可能已 close：丢弃新连接避免泄漏
                        if self.done.load(Ordering::SeqCst) {
                            drop(conn);
                            break;
                        }
                        let mut guard = self.connection.lock().await;
                        if self.done.load(Ordering::SeqCst) {
                            drop(conn);
                            break;
                        }
                        *guard = Some(conn);
                        self.connected.store(true, Ordering::SeqCst);
                        backoff = Duration::from_millis(200);
                    }
                    Err(e) => {
                        if let Some(perm) = e.strip_prefix("permanent:") {
                            eprintln!("{}", perm);
                            break;
                        }
                        eprintln!("Socket connection failed: {}", e);
                        self.sleep_or_done(backoff).await;
                        backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                        continue;
                    }
                }
            }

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
                // 事件驱动等待：notify_one 会为先到的消息保存许可，避免丢失唤醒
                tokio::select! {
                    _ = self.notify.notified() => {}
                    _ = self.done_notify.notified() => {}
                }
            };

            if let Err(e) = self.write_raw(payload.clone()).await {
                if self.done.load(Ordering::SeqCst) {
                    return;
                }
                eprintln!("Socket write failed, will reconnect: {:?}", e);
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

    async fn write_raw(&self, payload: Vec<u8>) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(test)]
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            return Err("injected write failure (test)".into());
        }
        if !self.connected.load(Ordering::SeqCst) {
            return Err("socket not connected".into());
        }
        let mut conn_guard = self.connection.lock().await;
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

        let critical = is_critical(&event.event_type);
        {
            let mut queue = self.send_queue.lock().unwrap_or_else(|e| e.into_inner());
            if !critical && queue.len() >= SOCKET_SEND_QUEUE_SIZE {
                return;
            }
            queue.push_back(format!("{}\n", json_data).into_bytes());
        }
        // notify_one 会保存许可，即使 run_loop 尚未开始等待也不会丢失唤醒
        self.notify.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn inject_next_write_failure(&self) {
        self.fail_next_write.store(true, Ordering::SeqCst);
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
            notify: self.notify.clone(),
            done: self.done.clone(),
            done_notify: self.done_notify.clone(),
            close_once: self.close_once.clone(),
            started: self.started.clone(),
            #[cfg(test)]
            fail_next_write: self.fail_next_write.clone(),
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

    fn test_event(et: EventType) -> Event {
        Event { event_type: et, name: "t".to_string(), show_name: "s".to_string(), id: "1".to_string() }
    }

    fn test_config() -> Arc<RwLock<DownloadConfig>> {
        let task = super::super::downloader::DownloadTask {
            url: "http://127.0.0.1:1/x".to_string(),
            save_path: "/tmp/tld_socket_test.bin".to_string(),
            show_name: "s".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        Arc::new(RwLock::new(DownloadConfig::new(
            vec![task], 1, 1, None, true, Some("127.0.0.1:1".to_string()), Some(true), "ua".to_string(), HashMap::new(),
        )))
    }

    #[tokio::test]
    async fn test_socket_queues_before_connect_and_replays_in_order() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(sock).lines();
            let mut out = Vec::new();
            while out.len() < 3 {
                let line = lines.next_line().await.unwrap().expect("client closed before replay finished");
                out.push(line);
            }
            out
        });

        let client = SocketClient::new(format!("127.0.0.1:{}", port), test_config());
        // 连接尚未建立时发送：关键事件必须排队而不是丢弃
        client.send_message(test_event(EventType::Start), HashMap::new()).await;
        client.send_message(test_event(EventType::Update), HashMap::new()).await;
        client.send_message(test_event(EventType::End), HashMap::new()).await;
        assert_eq!(client.queued_len(), 3);
        client.start();

        // 服务端逐行 await 读取（事件驱动，无固定轮询/内部短超时），外层超时仅作防挂死兜底
        let lines = tokio::time::timeout(Duration::from_secs(30), server)
            .await
            .expect("等待服务端接收重放消息超时")
            .unwrap();
        assert!(lines[0].contains("\"Type\":\"Start\""), "{:?}", lines);
        assert!(lines[1].contains("\"Type\":\"Update\""), "{:?}", lines);
        assert!(lines[2].contains("\"Type\":\"End\""), "{:?}", lines);
        client.close();
    }

    #[tokio::test]
    async fn test_socket_reconnects_after_write_failure_and_delivers_critical() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel::<String>();
        let server = tokio::spawn(async move {
            // 第一次连接：读到 Start 后立即断开，模拟连接中断
            let (sock1, _) = listener.accept().await.unwrap();
            let mut lines1 = BufReader::new(sock1).lines();
            let first_line = lines1
                .next_line()
                .await
                .unwrap()
                .expect("first connection closed before Start");
            let _ = first_tx.send(first_line);
            drop(lines1);

            // 第二次连接：必须收到之前写失败被放回队首的 Update 以及关键事件 End（顺序保持）
            let (sock2, _) = listener.accept().await.unwrap();
            let mut lines2 = BufReader::new(sock2).lines();
            let mut received = Vec::new();
            while !received.iter().any(|l: &String| l.contains("\"Type\":\"End\"")) {
                let line = lines2
                    .next_line()
                    .await
                    .unwrap()
                    .expect("second connection closed before End arrived");
                received.push(line);
            }
            received
        });

        let client = SocketClient::new(format!("127.0.0.1:{}", port), test_config());
        client.start();
        client.send_message(test_event(EventType::Start), HashMap::new()).await;

        // 用 oneshot 等待服务端确实收到第一连接上的 Start（事件驱动）
        let first_line = tokio::time::timeout(Duration::from_secs(30), first_rx)
            .await
            .expect("等待首连接 Start 超时")
            .unwrap();
        assert!(first_line.contains("\"Type\":\"Start\""), "{}", first_line);

        // 确定性注入下一次写失败：不依赖内核 RST/FIN 到达时机
        client.inject_next_write_failure();
        client.send_message(test_event(EventType::Update), HashMap::new()).await;
        client.send_message(test_event(EventType::End), HashMap::new()).await;

        let received = tokio::time::timeout(Duration::from_secs(30), server)
            .await
            .expect("等待重连后消息投递超时")
            .unwrap();
        assert_eq!(received.len(), 2, "第二次连接应恰好收到失败重放的 Update 与 End: {:?}", received);
        let update_pos = received
            .iter()
            .position(|l| l.contains("\"Type\":\"Update\""))
            .unwrap_or_else(|| panic!("缺少 Update: {:?}", received));
        let end_pos = received
            .iter()
            .position(|l| l.contains("\"Type\":\"End\""))
            .unwrap_or_else(|| panic!("缺少 End: {:?}", received));
        assert!(update_pos < end_pos, "重连后消息顺序应保持: {:?}", received);
        client.close();
    }

}
