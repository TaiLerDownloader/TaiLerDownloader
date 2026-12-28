use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::RwLock;
use super::downloader::{DownloadConfig, Event, EventType, ProgressCallback};
#[cfg(feature = "websocket")]
use super::websocket_client::WebSocketClient;
#[cfg(feature = "socket")]
use super::socket_client::SocketClient;

/// 保护 stderr 输出，防止多线程交错
static STDERR_LOCK: Mutex<()> = Mutex::new(());

struct DispatchItem {
    callback_func: Option<ProgressCallback>,
    event: Event,
    data: HashMap<String, serde_json::Value>,
    #[cfg(feature = "websocket")]
    ws_client: Option<Arc<tokio::sync::Mutex<WebSocketClient>>>,
    #[cfg(not(feature = "websocket"))]
    ws_client: Option<Arc<tokio::sync::Mutex<()>>>,
    #[cfg(feature = "socket")]
    socket_client: Option<Arc<tokio::sync::Mutex<SocketClient>>>,
    #[cfg(not(feature = "socket"))]
    socket_client: Option<Arc<tokio::sync::Mutex<()>>>,
    has_remote: bool,
    stopped: Arc<AtomicBool>,
}

/// 事件队列上限，防止回调阻塞时事件无限堆积占用内存
const MAX_PENDING_EVENTS: usize = 65536;
/// 远程回调单次发送等待上限，避免慢连接永久阻塞分发线程
const REMOTE_SEND_TIMEOUT: Duration = Duration::from_secs(15);

static DISPATCHER: once_cell::sync::Lazy<std::sync::mpsc::SyncSender<DispatchItem>> =
    once_cell::sync::Lazy::new(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<DispatchItem>(MAX_PENDING_EVENTS);
        std::thread::Builder::new()
            .name("tld-callback-dispatch".to_string())
            .spawn(move || {
                for item in rx {
                    dispatch_item(item);
                }
            })
            .expect("failed to spawn callback dispatcher thread");
        tx
    });

fn dispatch_item(item: DispatchItem) {
    if item.stopped.load(Ordering::SeqCst) {
        return;
    }

    let mut is_called = false;

    // 调用回调函数（在独立的宿主线程上执行，避免在 Tokio worker 中重入运行时）
    if let Some(callback_func) = item.callback_func {
        if let Ok(event_json) = serde_json::to_string(&item.event) {
            if let Ok(data_json) = serde_json::to_string(&item.data) {
                if let (Ok(c_event), Ok(c_data)) = (
                    std::ffi::CString::new(event_json),
                    std::ffi::CString::new(data_json),
                ) {
                    callback_func(c_event.as_ptr(), c_data.as_ptr());
                    is_called = true;
                }
            }
        }
    }

    // 发送WebSocket消息
    #[cfg(feature = "websocket")]
    if let Some(ref ws_client) = item.ws_client {
        if item.has_remote && !item.stopped.load(Ordering::SeqCst) {
            let client = ws_client.clone();
            let event = item.event.clone();
            let data = item.data.clone();
            let stopped = item.stopped.clone();
            let _ = super::export::runtime_handle().block_on(async move {
                let _ = tokio::time::timeout(REMOTE_SEND_TIMEOUT, async {
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    let client = client.lock().await;
                    client.send_message(event, data).await;
                }).await;
            });
            is_called = true;
        }
    }

    // 发送Socket消息
    #[cfg(feature = "socket")]
    if let Some(ref socket_client) = item.socket_client {
        if item.has_remote && !item.stopped.load(Ordering::SeqCst) {
            let client = socket_client.clone();
            let event = item.event.clone();
            let data = item.data.clone();
            let stopped = item.stopped.clone();
            let _ = super::export::runtime_handle().block_on(async move {
                let _ = tokio::time::timeout(REMOTE_SEND_TIMEOUT, async {
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    let client = client.lock().await;
                    client.send_message(event, data).await;
                }).await;
            });
            is_called = true;
        }
    }

    if !is_called {
        let silent = matches!(item.event.event_type, EventType::Update | EventType::Msg);
        if !silent {
            let _lock = STDERR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            eprintln!("警告: 没有回调函数 (event {:?}, data {:?})", item.event.name, item.data);
        }
    }
}

pub async fn send_message(
    event: Event,
    data: HashMap<String, serde_json::Value>,
    config: &Arc<RwLock<DownloadConfig>>,
    #[cfg(feature = "websocket")] ws_client: &Option<Arc<tokio::sync::Mutex<WebSocketClient>>>,
    #[cfg(not(feature = "websocket"))] ws_client: &Option<Arc<tokio::sync::Mutex<()>>>,
    #[cfg(feature = "socket")] socket_client: &Option<Arc<tokio::sync::Mutex<SocketClient>>>,
    #[cfg(not(feature = "socket"))] socket_client: &Option<Arc<tokio::sync::Mutex<()>>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (callback_func, has_remote, stopped) = {
        let cfg = config.read().await;
        (
            cfg.callback_func,
            cfg.callback_url.is_some(),
            cfg.stopped.clone(),
        )
    };

    if stopped.load(Ordering::SeqCst) {
        return Ok(());
    }

    let item = DispatchItem {
        callback_func,
        event,
        data,
        ws_client: ws_client.clone(),
        socket_client: socket_client.clone(),
        has_remote,
        stopped,
    };

    match DISPATCHER.try_send(item) {
        Ok(()) => {}
        Err(std::sync::mpsc::TrySendError::Full(item)) => {
            // 队列满时丢弃高频进度/提示事件；关键事件记录告警
            if !matches!(item.event.event_type, EventType::Update | EventType::Msg) {
                let _lock = STDERR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                eprintln!("警告: 事件队列已满，丢弃事件 {:?}", item.event.event_type);
            }
        }
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
            let _lock = STDERR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            eprintln!("警告: 事件分发线程已退出，丢弃事件");
        }
    }

    Ok(())
}
