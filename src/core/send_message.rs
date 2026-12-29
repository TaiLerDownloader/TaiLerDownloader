use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// 非关键事件（update/msg）允许积压的上限；超过后合并/丢弃，避免慢回调占满内存
const MAX_PENDING_NON_CRITICAL_EVENTS: usize = 4096;
/// 远程回调单次发送等待上限，避免慢连接永久阻塞分发线程
const REMOTE_SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// 队列中尚未处理的事件数
static PENDING_EVENTS: AtomicUsize = AtomicUsize::new(0);

fn is_critical_event(event_type: &EventType) -> bool {
    matches!(
        event_type,
        EventType::Start | EventType::StartOne | EventType::End | EventType::EndOne | EventType::Err
    )
}

/// 关键生命周期事件永不丢弃；update/msg 在队列积压时丢弃以保持内存有界
fn should_enqueue_event(event_type: &EventType, pending: usize, limit: usize) -> bool {
    is_critical_event(event_type) || pending < limit
}

static DISPATCHER: once_cell::sync::Lazy<std::sync::mpsc::Sender<DispatchItem>> =
    once_cell::sync::Lazy::new(|| {
        let (tx, rx) = std::sync::mpsc::channel::<DispatchItem>();
        std::thread::Builder::new()
            .name("tld-callback-dispatch".to_string())
            .spawn(move || {
                for item in rx {
                    dispatch_item(item);
                    PENDING_EVENTS.fetch_sub(1, Ordering::Relaxed);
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

    let pending = PENDING_EVENTS.load(Ordering::Relaxed);
    if !should_enqueue_event(&item.event.event_type, pending, MAX_PENDING_NON_CRITICAL_EVENTS) {
        // 高频进度/提示事件在积压时合并丢弃，关键事件不受影响
        return Ok(());
    }
    PENDING_EVENTS.fetch_add(1, Ordering::Relaxed);
    if DISPATCHER.send(item).is_err() {
        PENDING_EVENTS.fetch_sub(1, Ordering::Relaxed);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_critical_events_never_dropped() {
        for et in [EventType::Start, EventType::StartOne, EventType::End, EventType::EndOne, EventType::Err] {
            assert!(is_critical_event(&et));
            assert!(should_enqueue_event(&et, usize::MAX, 1));
        }
    }

    #[test]
    fn test_progress_events_dropped_when_backlog() {
        assert!(!is_critical_event(&EventType::Update));
        assert!(!is_critical_event(&EventType::Msg));
        assert!(should_enqueue_event(&EventType::Update, 0, 4));
        assert!(!should_enqueue_event(&EventType::Update, 4, 4));
        assert!(!should_enqueue_event(&EventType::Msg, 5, 4));
    }
}
