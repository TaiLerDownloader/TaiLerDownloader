use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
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
    /// 关键事件入队的信号量许可，分发完成后释放
    critical_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// 非关键事件（update/msg）允许积压的上限；超过后丢弃，避免慢回调占满内存
const MAX_PENDING_NON_CRITICAL_EVENTS: usize = 4096;
/// 单个回调 worker 的关键事件上限：达到上限时通过异步信号量对生产方施加背压，
/// 保证内存有界且关键事件永不丢弃。
const MAX_PENDING_CRITICAL_EVENTS: usize = 4096;
/// 独立回调 worker 线程上限（达到上限后其余回调共享 overflow worker）
const MAX_CALLBACK_WORKERS: usize = 64;
/// 远程回调单次发送等待上限，避免慢连接永久阻塞分发线程
const REMOTE_SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// 全局尚未处理的事件数（用于监控/测试）
static PENDING_EVENTS: AtomicUsize = AtomicUsize::new(0);

fn is_critical_event(event_type: &EventType) -> bool {
    matches!(
        event_type,
        EventType::Start | EventType::StartOne | EventType::End | EventType::EndOne | EventType::Err
    )
}

fn dispatch_item(item: DispatchItem) {
    if item.stopped.load(Ordering::SeqCst) {
        return;
    }

    let mut is_called = false;

    // 调用回调函数（在独立 worker 线程上执行，避免在 Tokio worker 中重入运行时）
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

    // 发送 WebSocket 消息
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

    // 发送 Socket 消息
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

struct WorkerQueues {
    critical: VecDeque<DispatchItem>,
    normal: VecDeque<DispatchItem>,
}

/// 独立回调 worker：每个回调键独占一个 worker 线程（上限后共享 overflow），
/// 避免一个阻塞的宿主回调队头阻塞其他下载器的回调。
struct CallbackWorker {
    queues: Mutex<WorkerQueues>,
    cv: Condvar,
    critical_permits: Arc<tokio::sync::Semaphore>,
}

impl CallbackWorker {
    fn spawn() -> Arc<Self> {
        let worker = Arc::new(CallbackWorker {
            queues: Mutex::new(WorkerQueues {
                critical: VecDeque::new(),
                normal: VecDeque::new(),
            }),
            cv: Condvar::new(),
            critical_permits: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_CRITICAL_EVENTS)),
        });
        let worker_thread = worker.clone();
        let _ = std::thread::Builder::new()
            .name("tld-callback-worker".to_string())
            .stack_size(512 * 1024)
            .spawn(move || {
                loop {
                    let item = {
                        let mut guard = worker_thread.queues.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(item) = guard.critical.pop_front() {
                                break item;
                            }
                            if let Some(item) = guard.normal.pop_front() {
                                break item;
                            }
                            guard = worker_thread.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    dispatch_item(item);
                    PENDING_EVENTS.fetch_sub(1, Ordering::Relaxed);
                }
            });
        worker
    }

    fn enqueue_critical(&self, item: DispatchItem) {
        let mut guard = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        guard.critical.push_back(item);
        self.cv.notify_one();
    }

    /// 返回 false 表示非关键事件达到积压上限被丢弃
    fn enqueue_normal(&self, item: DispatchItem) -> bool {
        let mut guard = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        if guard.normal.len() >= MAX_PENDING_NON_CRITICAL_EVENTS {
            return false;
        }
        guard.normal.push_back(item);
        self.cv.notify_one();
        true
    }
}

struct WorkerRegistry {
    overflow: Arc<CallbackWorker>,
    by_key: HashMap<usize, Arc<CallbackWorker>>,
}

static WORKERS: once_cell::sync::Lazy<Mutex<WorkerRegistry>> = once_cell::sync::Lazy::new(|| {
    Mutex::new(WorkerRegistry {
        overflow: CallbackWorker::spawn(),
        by_key: HashMap::new(),
    })
});

fn callback_key(
    callback_func: Option<ProgressCallback>,
    #[cfg(feature = "websocket")] ws_client: &Option<Arc<tokio::sync::Mutex<WebSocketClient>>>,
    #[cfg(not(feature = "websocket"))] ws_client: &Option<Arc<tokio::sync::Mutex<()>>>,
    #[cfg(feature = "socket")] socket_client: &Option<Arc<tokio::sync::Mutex<SocketClient>>>,
    #[cfg(not(feature = "socket"))] socket_client: &Option<Arc<tokio::sync::Mutex<()>>>,
) -> usize {
    if let Some(func) = callback_func {
        return func as *const () as usize;
    }
    #[cfg(feature = "websocket")]
    if let Some(ws) = ws_client {
        return Arc::as_ptr(ws) as usize;
    }
    #[cfg(feature = "socket")]
    if let Some(sock) = socket_client {
        return Arc::as_ptr(sock) as usize;
    }
    let _ = (ws_client, socket_client);
    0
}

fn worker_for_key(key: usize) -> Arc<CallbackWorker> {
    let mut reg = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(worker) = reg.by_key.get(&key) {
        return worker.clone();
    }
    if reg.by_key.len() >= MAX_CALLBACK_WORKERS {
        return reg.overflow.clone();
    }
    let worker = CallbackWorker::spawn();
    reg.by_key.insert(key, worker.clone());
    worker
}

/// 关键事件永不丢弃；update/msg 在队列积压时丢弃以保持内存有界
#[allow(dead_code)]
fn should_enqueue_event(event_type: &EventType, pending: usize, limit: usize) -> bool {
    is_critical_event(event_type) || pending < limit
}

#[cfg(test)]
pub(crate) fn pending_event_count() -> usize {
    PENDING_EVENTS.load(Ordering::Relaxed)
}

/// 涉及共享回调分发线程的测试需串行，避免慢回调互相干扰断言
#[cfg(test)]
pub(crate) static CALLBACK_TEST_LOCK: Mutex<()> = Mutex::new(());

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

    let critical = is_critical_event(&event.event_type);
    let key = callback_key(callback_func, ws_client, socket_client);
    let worker = worker_for_key(key);

    let mut item = DispatchItem {
        callback_func,
        event,
        data,
        ws_client: ws_client.clone(),
        socket_client: socket_client.clone(),
        has_remote,
        stopped,
        critical_permit: None,
    };

    if critical {
        // 关键事件：信号量背压保证队列有界且事件永不丢弃
        let permit = worker
            .critical_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "callback critical queue closed".to_string())?;
        item.critical_permit = Some(permit);
        PENDING_EVENTS.fetch_add(1, Ordering::Relaxed);
        worker.enqueue_critical(item);
    } else {
        // 非关键事件：积压超限直接丢弃，避免慢回调占满内存
        PENDING_EVENTS.fetch_add(1, Ordering::Relaxed);
        if !worker.enqueue_normal(item) {
            PENDING_EVENTS.fetch_sub(1, Ordering::Relaxed);
        }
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
        let pending_after_updates = pending_event_count();
        assert!(
            pending_after_updates <= MAX_PENDING_NON_CRITICAL_EVENTS + 2,
            "待处理事件应受背压上限约束，实际 {}",
            pending_after_updates
        );

        // 2) 队列积压期间发送关键事件：全部入队且不阻塞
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
        let seen_updates = SLOW_UPDATE_SEEN.load(Ordering::SeqCst);
        assert!(
            seen_updates > 0 && seen_updates <= MAX_PENDING_NON_CRITICAL_EVENTS + 512,
            "进度事件应被背压限制（允许入队期间已被消费的少量事件），实际投递 {}",
            seen_updates
        );
    }

    static ISO_TX: Mutex<Option<tokio::sync::mpsc::UnboundedSender<&'static str>>> = Mutex::new(None);
    static ISO_RELEASE: Mutex<bool> = Mutex::new(false);
    static ISO_RELEASE_CV: Condvar = Condvar::new();

    fn iso_send(msg: &'static str) {
        let guard = ISO_TX.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(msg);
        }
    }

    extern "C" fn blocking_callback(_event: *const std::ffi::c_char, _data: *const std::ffi::c_char) {
        iso_send("blocked_entered");
        let mut released = ISO_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
        while !*released {
            released = ISO_RELEASE_CV.wait(released).unwrap_or_else(|e| e.into_inner());
        }
        drop(released);
        iso_send("blocked_exited");
    }

    extern "C" fn fast_callback(_event: *const std::ffi::c_char, _data: *const std::ffi::c_char) {
        iso_send("fast");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_blocking_callback_does_not_head_of_line_block_other_callbacks() {
        let _serial = CALLBACK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *ISO_RELEASE.lock().unwrap_or_else(|e| e.into_inner()) = false;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
        *ISO_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);

        let task = super::super::downloader::DownloadTask {
            url: "http://127.0.0.1:1/x".to_string(),
            save_path: "/tmp/tld_isolation.bin".to_string(),
            show_name: "iso".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        };
        let cfg_blocked = Arc::new(RwLock::new(DownloadConfig::new(
            vec![task.clone()], 1, 1, Some(blocking_callback), false, None, None, "ua".to_string(), HashMap::new(),
        )));
        let cfg_fast = Arc::new(RwLock::new(DownloadConfig::new(
            vec![task], 1, 1, Some(fast_callback), false, None, None, "ua".to_string(), HashMap::new(),
        )));
        let ws_client = None;
        let socket_client = None;

        let _ = send_message(
            Event { event_type: EventType::Start, name: "blocked".into(), show_name: "iso".into(), id: "1".into() },
            HashMap::new(), &cfg_blocked, &ws_client, &socket_client,
        ).await;
        // 通过回调内发送的事件信号确定性等待阻塞回调进入
        let entered = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待阻塞回调进入超时")
            .expect("回调信号通道关闭");
        assert_eq!(entered, "blocked_entered");

        // 另一个回调应能独立投递，不被阻塞回调队头阻塞
        let _ = send_message(
            Event { event_type: EventType::Start, name: "fast".into(), show_name: "iso".into(), id: "2".into() },
            HashMap::new(), &cfg_fast, &ws_client, &socket_client,
        ).await;
        let fast = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待独立回调投递超时（疑似被阻塞回调队头阻塞）")
            .expect("回调信号通道关闭");
        assert_eq!(fast, "fast", "其他下载器回调不应被阻塞回调队头阻塞");

        // 条件变量释放阻塞回调，并等待其真正退出，避免测试间残留后台线程状态
        {
            let mut released = ISO_RELEASE.lock().unwrap_or_else(|e| e.into_inner());
            *released = true;
            ISO_RELEASE_CV.notify_all();
        }
        let exited = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("等待阻塞回调退出超时")
            .expect("回调信号通道关闭");
        assert_eq!(exited, "blocked_exited");
        *ISO_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

}
