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

/// 原子地预占一个待处理事件槽位：
/// - 关键事件无条件入队（永不丢弃）；
/// - 非关键事件使用 CAS 严格限制在 MAX_PENDING_NON_CRITICAL_EVENTS 以内；
/// 返回 false 表示该事件应被合并丢弃。
fn reserve_event_slot(event_type: &EventType) -> bool {
    if is_critical_event(event_type) {
        PENDING_EVENTS.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    let limit = MAX_PENDING_NON_CRITICAL_EVENTS;
    let mut current = PENDING_EVENTS.load(Ordering::Relaxed);
    loop {
        if current >= limit {
            return false;
        }
        match PENDING_EVENTS.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

#[cfg(test)]
pub(crate) fn pending_event_count() -> usize {
    PENDING_EVENTS.load(Ordering::Relaxed)
}

/// 涉及共享回调分发线程的测试需串行，避免慢回调互相干扰断言
#[cfg(test)]
pub(crate) static CALLBACK_TEST_LOCK: Mutex<()> = Mutex::new(());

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
    if !reserve_event_slot(&item.event.event_type) {
        return Ok(());
    }
    if DISPATCHER.send(item).is_err() {
        PENDING_EVENTS.fetch_sub(1, Ordering::Relaxed);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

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

    static SLOW_CRITICAL_SEEN: AtomicUsize = AtomicUsize::new(0);
    static SLOW_UPDATE_SEEN: AtomicUsize = AtomicUsize::new(0);
    static SLOW_MARKER: &str = "tld-backpressure-stress";

    extern "C" fn slow_callback(event: *const std::ffi::c_char, _data: *const std::ffi::c_char) {
        if event.is_null() {
            return;
        }
        let text = unsafe { std::ffi::CStr::from_ptr(event) }.to_string_lossy();
        if !text.contains(SLOW_MARKER) {
            return;
        }
        let parsed: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => return,
        };
        let ty = parsed.get("Type").and_then(|v| v.as_str()).unwrap_or("");
        match ty {
            "start" | "startOne" | "end" | "endOne" | "err" => {
                SLOW_CRITICAL_SEEN.fetch_add(1, Ordering::SeqCst);
            }
            _ => {
                SLOW_UPDATE_SEEN.fetch_add(1, Ordering::SeqCst);
                // 模拟慢回调（仅对进度事件施加延迟，避免测试过慢）
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_slow_callback_backpressure_keeps_critical_events() {
        let _serial = CALLBACK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        SLOW_CRITICAL_SEEN.store(0, Ordering::SeqCst);
        SLOW_UPDATE_SEEN.store(0, Ordering::SeqCst);

        let task = super::super::downloader::DownloadTask {
            url: "http://127.0.0.1:1/x".to_string(),
            save_path: "/tmp/tld_backpressure.bin".to_string(),
            show_name: SLOW_MARKER.to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        let mut config = DownloadConfig::new(
            vec![task], 1, 1, Some(slow_callback), false, None, None, "ua".to_string(), HashMap::new(),
        );
        config.show_name = SLOW_MARKER.to_string();
        let config = Arc::new(RwLock::new(config));

        let ws_client = None;
        let socket_client = None;

        // 1) 大量进度事件在慢回调下入队；send_message 必须快速返回（不阻塞下载）
        let started = std::time::Instant::now();
        for i in 0..20_000u32 {
            let event = Event {
                event_type: EventType::Update,
                name: format!("{} update {}", SLOW_MARKER, i),
                show_name: SLOW_MARKER.to_string(),
                id: "1".to_string(),
            };
            let _ = send_message(event, HashMap::new(), &config, &ws_client, &socket_client).await;
        }
        let enqueue_elapsed = started.elapsed();
        assert!(
            enqueue_elapsed < Duration::from_secs(2),
            "慢回调不应阻塞事件入队，实际耗时 {:?}",
            enqueue_elapsed
        );
        // 待处理数应在非关键上限附近有界（允许正在被回调消费的一项）
        let pending_after_updates = pending_event_count();
        assert!(
            pending_after_updates <= MAX_PENDING_NON_CRITICAL_EVENTS + 2,
            "待处理事件应受背压上限约束，实际 {}",
            pending_after_updates
        );

        // 2) 队列积压期间发送关键事件：必须永不丢弃且入队不阻塞
        let critical_total = 60usize;
        let critical_started = std::time::Instant::now();
        for i in 0..critical_total {
            let event_type = match i % 4 {
                0 => EventType::Start,
                1 => EventType::StartOne,
                2 => EventType::EndOne,
                _ => EventType::End,
            };
            let event = Event {
                event_type,
                name: format!("{} critical {}", SLOW_MARKER, i),
                show_name: SLOW_MARKER.to_string(),
                id: "1".to_string(),
            };
            let _ = send_message(event, HashMap::new(), &config, &ws_client, &socket_client).await;
        }
        assert!(
            critical_started.elapsed() < Duration::from_secs(1),
            "关键事件入队不应被慢回调阻塞"
        );

        // 等待所有关键事件被投递（慢回调处理完积压的进度事件后仍必须投递全部关键事件）
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while SLOW_CRITICAL_SEEN.load(Ordering::SeqCst) < critical_total
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            SLOW_CRITICAL_SEEN.load(Ordering::SeqCst),
            critical_total,
            "关键事件不得因队列积压/慢回调被丢弃"
        );
        // 非关键事件被有界丢弃（远小于提交的 20000 条）
        let seen_updates = SLOW_UPDATE_SEEN.load(Ordering::SeqCst);
        assert!(
            seen_updates > 0 && seen_updates <= MAX_PENDING_NON_CRITICAL_EVENTS + 512,
            "进度事件应被背压限制（允许入队期间已被消费的少量事件），实际投递 {}",
            seen_updates
        );
    }
}
