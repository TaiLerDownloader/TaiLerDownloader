use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use super::downloader::{HSDownloader, DownloadTask, DownloadConfig, Event, EventType, HostPolicy, UA};
use super::send_message::send_message;
use super::license_output::output_license_once;

/// FFI 输入边界上限，避免超大/异常输入造成无界内存分配
pub(crate) const MAX_TASKS: usize = 10_000;
pub(crate) const MAX_TASKS_JSON_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_HEADERS_JSON_BYTES: usize = 256 * 1024;
pub(crate) const MAX_URL_LEN: usize = 8192;
pub(crate) const MAX_SHOW_NAME_LEN: usize = 1024;
pub(crate) const MAX_TASK_ID_LEN: usize = 256;
pub(crate) const MAX_HEADER_COUNT: usize = 128;
pub(crate) const MAX_HEADER_NAME_LEN: usize = 256;
pub(crate) const MAX_HEADER_VALUE_LEN: usize = 8192;
pub(crate) const MAX_USER_AGENT_LEN: usize = 1024;
pub(crate) const MAX_CALLBACK_URL_LEN: usize = 2048;

lazy_static::lazy_static! {
    static ref RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
}

/// 获取全局运行时句柄（供 WebSocket/Socket 客户端等后台任务使用）
pub(crate) fn runtime_handle() -> tokio::runtime::Handle {
    RUNTIME.handle().clone()
}

/// 在全局运行时上阻塞执行 future。
/// 如果当前线程已经处于某个 Tokio 运行时上下文中（例如宿主在 Tokio 线程里调用导出 API），
/// 则把 future 放到独立线程执行，避免 "Cannot start a runtime from within a runtime" panic。
pub(crate) fn block_on<F>(future: F) -> F::Output
where
    F: std::future::Future + Send,
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| match scope.spawn(|| RUNTIME.block_on(future)).join() {
            Ok(value) => value,
            Err(payload) => std::panic::resume_unwind(payload),
        })
    } else {
        RUNTIME.block_on(future)
    }
}

/// 获取全局锁，锁中毒时恢复内部数据，避免 FFI 边界 panic
pub(crate) fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 已释放句柄的墓碑记录上限：用于检测重复释放（double free）与释放后使用（use-after-free）
const MAX_RETIRED_HANDLES: usize = 4096;
/// 追踪由 FFI 分配并交给宿主的字符串指针上限，用于检测重复 free_string
const MAX_TRACKED_FFI_STRINGS: usize = 65_536;

struct HandleRegistry {
    next_id: i32,
    active: HashMap<i32, Arc<HSDownloader>>,
    retired: VecDeque<i32>,
    retired_set: HashSet<i32>,
}

static HANDLE_REGISTRY: once_cell::sync::Lazy<Mutex<HandleRegistry>> =
    once_cell::sync::Lazy::new(|| {
        Mutex::new(HandleRegistry {
            next_id: 0,
            active: HashMap::new(),
            retired: VecDeque::new(),
            retired_set: HashSet::new(),
        })
    });

/// 注册下载器句柄，返回单调递增的正整数 ID（不破坏既有导出语义）
pub(crate) fn register_downloader(downloader: Arc<HSDownloader>) -> i32 {
    let mut reg = lock_or_recover(&HANDLE_REGISTRY);
    let next = reg.next_id.wrapping_add(1);
    reg.next_id = if next <= 0 { 1 } else { next };
    let id = reg.next_id;
    reg.active.insert(id, downloader);
    id
}

/// 查找活跃句柄；若句柄已释放则记录安全告警（不触发 UB）
pub(crate) fn lookup_downloader(id: i32) -> Option<Arc<HSDownloader>> {
    let reg = lock_or_recover(&HANDLE_REGISTRY);
    if let Some(d) = reg.active.get(&id) {
        return Some(d.clone());
    }
    if reg.retired_set.contains(&id) {
        eprintln!("[SECURITY] use-after-release of downloader handle {}", id);
    }
    None
}

/// 释放句柄；重复释放会被识别并记录告警（不破坏幂等返回 0 的兼容语义）
pub(crate) fn remove_downloader(id: i32) -> Option<Arc<HSDownloader>> {
    let mut reg = lock_or_recover(&HANDLE_REGISTRY);
    if let Some(d) = reg.active.remove(&id) {
        if reg.retired_set.len() >= MAX_RETIRED_HANDLES {
            if let Some(old) = reg.retired.pop_front() {
                reg.retired_set.remove(&old);
            }
        }
        reg.retired.push_back(id);
        reg.retired_set.insert(id);
        return Some(d);
    }
    if reg.retired_set.contains(&id) {
        eprintln!("[SECURITY] double release of downloader handle {}", id);
    }
    None
}

#[cfg(test)]
pub(crate) fn handle_state(id: i32) -> &'static str {
    let reg = lock_or_recover(&HANDLE_REGISTRY);
    if reg.active.contains_key(&id) {
        "active"
    } else if reg.retired_set.contains(&id) {
        "retired"
    } else {
        "unknown"
    }
}

const FFI_STRING_HEADER_SIZE: usize = 24; // [magic:u64][pad:u32+reserved:u32][len:u64] immediately before payload
const MAX_QUARANTINE_STRINGS: usize = 4096;

struct FfiStringRegistry {
    /// payload 指针 -> 分配时随机 magic（代际标签）
    tracked: HashMap<usize, u64>,
    order: VecDeque<usize>,
    /// 刚释放地址的隔离区，避免分配器立刻复用同一地址导致旧指针误释放新对象
    quarantine: VecDeque<usize>,
    quarantine_set: HashSet<usize>,
    magic_counter: u64,
    magic_seed: u64,
}

static FFI_STRINGS: once_cell::sync::Lazy<Mutex<FfiStringRegistry>> =
    once_cell::sync::Lazy::new(|| {
        let seed = random_u64();
        Mutex::new(FfiStringRegistry {
            tracked: HashMap::new(),
            order: VecDeque::new(),
            quarantine: VecDeque::new(),
            quarantine_set: HashSet::new(),
            magic_counter: 0,
            magic_seed: seed | 1,
        })
    });

fn random_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    h.write_u64(nanos);
    h.write_u64(std::process::id() as u64);
    h.write_usize(&h as *const _ as usize);
    h.finish()
}

fn next_ffi_magic(reg: &mut FfiStringRegistry) -> u64 {
    reg.magic_counter = reg.magic_counter.wrapping_add(1);
    let mix = reg.magic_counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let magic = reg.magic_seed ^ mix.rotate_left(17);
    if magic == 0 { 1 } else { magic }
}

/// 分配带随机 magic 头与随机前缀偏移的 C 字符串，并登记指针所有权。
/// 返回的 payload 指针包含 NUL 结尾；调用方只能通过 free_string 释放。
fn into_tracked_c_string(value: String) -> *mut std::ffi::c_char {
    let mut value = value;
    if let Some(pos) = value.find('\0') {
        value.truncate(pos);
    }
    let bytes = value.into_bytes();
    let len = bytes.len();
    for attempt in 0..64usize {
        let base_rand = random_u64() as usize;
        let pad = (base_rand.wrapping_add(attempt * 13)) % 256;
        let total = pad + FFI_STRING_HEADER_SIZE + len + 1;
        let mut alloc = vec![0u8; total].into_boxed_slice();
        let base = alloc.as_mut_ptr();
        let payload_ptr = unsafe { base.add(pad + FFI_STRING_HEADER_SIZE) };
        let addr = payload_ptr as usize;
        let mut reg = lock_or_recover(&FFI_STRINGS);
        if reg.tracked.contains_key(&addr) || reg.quarantine_set.contains(&addr) {
            continue;
        }
        let magic = next_ffi_magic(&mut reg);
        unsafe {
            let header = base.add(pad);
            std::ptr::write_unaligned(header as *mut u64, magic);
            std::ptr::write_unaligned(header.add(8) as *mut u32, pad as u32);
            std::ptr::write_unaligned(header.add(12) as *mut u32, 0u32);
            std::ptr::write_unaligned(header.add(16) as *mut u64, len as u64);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), payload_ptr, len);
            *payload_ptr.add(len) = 0;
        }
        // 防止 alloc 被 drop：转换为裸指针释放权
        let raw = Box::into_raw(alloc) as *mut u8;
        debug_assert_eq!(raw as usize, base as usize);
        reg.tracked.insert(addr, magic);
        reg.order.push_back(addr);
        while reg.order.len() > MAX_TRACKED_FFI_STRINGS {
            if let Some(old) = reg.order.pop_front() {
                reg.tracked.remove(&old);
            }
        }
        return payload_ptr as *mut std::ffi::c_char;
    }
    // 极端情况下（几乎不可能）回退到普通 CString 并登记随机 magic 头不可用：直接返回空串指针
    let empty = std::ffi::CString::new("{}").expect("static string has no NUL");
    let ptr = empty.into_raw();
    let mut reg = lock_or_recover(&FFI_STRINGS);
    let magic = next_ffi_magic(&mut reg);
    // 该回退指针没有 magic 头，不登记 tracked，仅保证不崩溃
    let _ = magic;
    ptr
}

/// 校验指针所有权与随机 magic 后释放；重复释放/野指针/地址复用均被拦截。
fn free_tracked_ffi_string(ptr: *mut std::ffi::c_char) -> bool {
    let addr = ptr as usize;
    let expected_magic = {
        let reg = lock_or_recover(&FFI_STRINGS);
        match reg.tracked.get(&addr) {
            Some(m) => *m,
            None => return false,
        }
    };
    // tracked 只包含本库分配的地址，读取其紧邻 payload 之前的头部是安全的
    let header = unsafe { (ptr as *const u8).sub(FFI_STRING_HEADER_SIZE) };
    let magic = unsafe { std::ptr::read_unaligned(header as *const u64) };
    if magic != expected_magic {
        return false;
    }
    let pad = unsafe { std::ptr::read_unaligned(header.add(8) as *const u32) } as usize;
    let len = unsafe { std::ptr::read_unaligned(header.add(16) as *const u64) } as usize;
    if pad > (1 << 20) || len > (1 << 30) {
        return false;
    }
    let base_addr = addr - FFI_STRING_HEADER_SIZE - pad;
    let total = pad + FFI_STRING_HEADER_SIZE + len + 1;

    {
        let mut reg = lock_or_recover(&FFI_STRINGS);
        reg.tracked.remove(&addr);
        if reg.quarantine_set.len() >= MAX_QUARANTINE_STRINGS {
            if let Some(old) = reg.quarantine.pop_front() {
                reg.quarantine_set.remove(&old);
            }
        }
        reg.quarantine.push_back(addr);
        reg.quarantine_set.insert(addr);
    }
    unsafe {
        let slice_ptr = std::ptr::slice_from_raw_parts_mut(base_addr as *mut u8, total);
        drop(Box::from_raw(slice_ptr));
    }
    true
}

#[cfg(test)]
fn is_ffi_string_tracked(ptr: *mut std::ffi::c_char) -> bool {
    let reg = lock_or_recover(&FFI_STRINGS);
    reg.tracked.contains_key(&(ptr as usize))
}

/// FFI 边界 panic 兜底：捕获 Rust panic，避免跨越 extern "C"/JNI 边界导致进程 abort。
pub(crate) fn ffi_guard<T, F: FnOnce() -> T>(default: T, f: F) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(_) => {
            eprintln!("[SECURITY] panic caught at FFI boundary");
            default
        }
    }
}

/// 读取带长度上限的 C 字符串；返回 Ok(None) 表示空字符串/空指针，Err 表示非法输入。
/// 扫描最多 max_len+1 字节，避免非 NUL 结尾的 buffer 造成无界扫描（指针有效性仍由调用方保证）。
pub(crate) fn read_c_string_bounded(ptr: *const i8, max_len: usize) -> Result<Option<String>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    let mut len = 0usize;
    unsafe {
        while len <= max_len {
            let byte = *(ptr as *const u8).add(len);
            if byte == 0 {
                break;
            }
            len += 1;
        }
    }
    if len > max_len {
        return Err(format!("string too long or not NUL-terminated (max {})", max_len));
    }
    if len == 0 {
        return Ok(None);
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    let s = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8 string".to_string())?;
    Ok(Some(s.to_string()))
}

pub(crate) fn validate_tasks(tasks: &[DownloadTask]) -> Result<(), String> {
    if tasks.is_empty() {
        return Err("task list is empty".to_string());
    }
    if tasks.len() > MAX_TASKS {
        return Err(format!("too many tasks ({} > {})", tasks.len(), MAX_TASKS));
    }
    for (idx, task) in tasks.iter().enumerate() {
        if task.url.trim().is_empty() || task.url.len() > MAX_URL_LEN || task.url.chars().any(|c| c.is_control()) {
            return Err(format!("task[{}] has invalid URL", idx));
        }
        super::file_utils::validate_save_path(&task.save_path)
            .map_err(|e| format!("task[{}] {}", idx, e))?;
        if task.show_name.len() > MAX_SHOW_NAME_LEN || task.show_name.contains('\0') {
            return Err(format!("task[{}] has invalid show_name", idx));
        }
        if task.id.len() > MAX_TASK_ID_LEN || task.id.contains('\0') {
            return Err(format!("task[{}] has invalid id", idx));
        }
        validate_headers(&task.headers)
            .map_err(|e| format!("task[{}] {}", idx, e))?;
    }
    Ok(())
}

pub(crate) fn validate_headers(headers: &HashMap<String, String>) -> Result<(), String> {
    if headers.len() > MAX_HEADER_COUNT {
        return Err(format!("too many headers ({} > {})", headers.len(), MAX_HEADER_COUNT));
    }
    for (name, value) in headers {
        if name.is_empty() || name.len() > MAX_HEADER_NAME_LEN || value.len() > MAX_HEADER_VALUE_LEN {
            return Err("header name/value is empty or too long".to_string());
        }
        if name.parse::<http::header::HeaderName>().is_err() {
            return Err(format!("invalid header name: {:?}", name));
        }
        if value.parse::<http::header::HeaderValue>().is_err() {
            return Err(format!("invalid header value for {:?}", name));
        }
    }
    Ok(())
}

pub(crate) fn validate_user_agent(user_agent: &str) -> Result<(), String> {
    if user_agent.len() > MAX_USER_AGENT_LEN || user_agent.chars().any(|c| c.is_control()) {
        return Err("invalid user_agent".to_string());
    }
    Ok(())
}

fn parse_tasks_json(tasks_data: *const i8) -> Result<Vec<DownloadTask>, String> {
    if tasks_data.is_null() {
        return Err("tasks_data is null".to_string());
    }
    let tasks_json = read_c_string_bounded(tasks_data, MAX_TASKS_JSON_BYTES)?
        .ok_or_else(|| "tasks_data is empty".to_string())?;
    let tasks: Vec<DownloadTask> = serde_json::from_str(&tasks_json)
        .map_err(|e| format!("解析任务数据失败: {:?}", e))?;
    validate_tasks(&tasks)?;
    Ok(tasks)
}

fn parse_headers_json(headers_json: *const i8) -> Result<HashMap<String, String>, String> {
    if headers_json.is_null() {
        return Ok(HashMap::new());
    }
    let headers_str = match read_c_string_bounded(headers_json, MAX_HEADERS_JSON_BYTES)? {
        Some(s) => s,
        None => return Ok(HashMap::new()),
    };
    let headers: HashMap<String, String> = serde_json::from_str(&headers_str)
        .map_err(|e| format!("解析 headers 数据失败: {:?}", e))?;
    validate_headers(&headers)?;
    Ok(headers)
}

fn create_downloader_from_config(config: DownloadConfig) -> (i32, Arc<HSDownloader>) {
    let downloader = Arc::new(HSDownloader::new(config));
    let downloader_id = register_downloader(downloader.clone());
    (downloader_id, downloader)
}

const MAX_THREAD_COUNT: usize = 1024;

fn normalize_thread_count(thread_count: i32) -> usize {
    if thread_count <= 0 {
        (num_cpus::get() * 2).min(MAX_THREAD_COUNT)
    } else {
        (thread_count as usize).min(MAX_THREAD_COUNT)
    }
}

fn normalize_chunk_size_mb(chunk_size_mb: i32) -> usize {
    if chunk_size_mb <= 0 {
        10
    } else {
        chunk_size_mb as usize
    }
}

fn spawn_run(downloader: Arc<HSDownloader>, multiple: bool) {
    RUNTIME.spawn(async move {
        let result = if multiple {
            downloader.start_multiple_downloads().await
        } else {
            downloader.start_download().await
        };

        if let Err(e) = result {
            if !downloader.is_stopped().await {
                let event = Event {
                    event_type: EventType::Err,
                    name: "错误".to_string(),
                    show_name: String::new(),
                    id: String::new(),
                };

                let mut data = HashMap::new();
                data.insert("Error".to_string(), serde_json::Value::String(e.to_string()));

                let config = downloader.config.clone();
                let ws_client = downloader.ws_client.clone();
                let socket_client = downloader.socket_client.clone();

                let _ = send_message(event, data, &config, &ws_client, &socket_client).await;
            }
        }
    });
}

fn start_download_impl(
    tasks_data: *const i8,
    task_count: i32,
    thread_count: i32,
    chunk_size_mb: i32,
    callback: usize,
    use_callback_url: bool,
    user_agent: *const i8,
    remote_callback_url: *const i8,
    use_socket: *const bool,
    is_multiple: *const bool,
    headers_json: *const i8,
) -> i32 {
    output_license_once();

    if tasks_data.is_null() || task_count <= 0 {
        eprintln!("无效参数: tasks_data={:?}, task_count={}", tasks_data, task_count);
        return -1;
    }

    let tasks = match parse_tasks_json(tasks_data) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("任务数据无效: {}", e);
            return -1;
        }
    };

    let callback_url = match read_c_string_bounded(remote_callback_url, MAX_CALLBACK_URL_LEN) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("remote_callback_url 无效: {}", e);
            return -1;
        }
    };

    let use_socket_val = if !use_socket.is_null() {
        Some(unsafe { *use_socket })
    } else {
        None
    };

    let is_multiple_val = if !is_multiple.is_null() {
        unsafe { *is_multiple }
    } else {
        false
    };

    let callback_func = if callback != 0 {
        unsafe {
            Some(std::mem::transmute::<usize, super::downloader::ProgressCallback>(callback))
        }
    } else {
        None
    };

    let global_headers = match parse_headers_json(headers_json) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("headers 数据无效: {}", e);
            return -1;
        }
    };

    let ua = match read_c_string_bounded(user_agent, MAX_USER_AGENT_LEN) {
        Ok(Some(ua)) => {
            if let Err(e) = validate_user_agent(&ua) {
                eprintln!("user_agent 无效: {}", e);
                return -1;
            }
            ua
        }
        Ok(None) => UA.to_string(),
        Err(e) => {
            eprintln!("user_agent 无效: {}", e);
            return -1;
        }
    };

    let config = DownloadConfig::new(
        tasks,
        normalize_thread_count(thread_count),
        normalize_chunk_size_mb(chunk_size_mb),
        callback_func,
        use_callback_url,
        callback_url,
        use_socket_val,
        ua,
        global_headers,
    );

    let (downloader_id, downloader) = create_downloader_from_config(config);
    spawn_run(downloader, is_multiple_val);
    downloader_id
}

fn get_downloader_impl(
    tasks_data: *const i8,
    task_count: i32,
    thread_count: i32,
    chunk_size_mb: i32,
    callback: usize,
    use_callback_url: bool,
    user_agent: *const i8,
    remote_callback_url: *const i8,
    use_socket: *const bool,
    headers_json: *const i8,
) -> i32 {
    output_license_once();

    if tasks_data.is_null() || task_count <= 0 {
        return -1;
    }

    let tasks = match parse_tasks_json(tasks_data) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("任务数据无效: {}", e);
            return -1;
        }
    };

    let callback_url = match read_c_string_bounded(remote_callback_url, MAX_CALLBACK_URL_LEN) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("remote_callback_url 无效: {}", e);
            return -1;
        }
    };

    let use_socket_val = if !use_socket.is_null() {
        Some(unsafe { *use_socket })
    } else {
        None
    };

    let callback_func = if callback != 0 {
        unsafe {
            Some(std::mem::transmute::<usize, super::downloader::ProgressCallback>(callback))
        }
    } else {
        None
    };

    let global_headers = match parse_headers_json(headers_json) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("headers 数据无效: {}", e);
            return -1;
        }
    };

    let ua = match read_c_string_bounded(user_agent, MAX_USER_AGENT_LEN) {
        Ok(Some(ua)) => {
            if let Err(e) = validate_user_agent(&ua) {
                eprintln!("user_agent 无效: {}", e);
                return -1;
            }
            ua
        }
        Ok(None) => UA.to_string(),
        Err(e) => {
            eprintln!("user_agent 无效: {}", e);
            return -1;
        }
    };

    let config = DownloadConfig::new(
        tasks,
        normalize_thread_count(thread_count),
        normalize_chunk_size_mb(chunk_size_mb),
        callback_func,
        use_callback_url,
        callback_url,
        use_socket_val,
        ua,
        global_headers,
    );

    create_downloader_from_config(config).0
}

fn start_download_id_impl(id: i32) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            spawn_run(d, false);
            0
        }
        None => -1,
    }
}

fn start_multiple_downloads_id_impl(id: i32) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            spawn_run(d, true);
            0
        }
        None => -1,
    }
}

fn pause_download_impl(id: i32) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            block_on(async {
                d.pause_download().await;
            });
            0
        }
        None => {
            // 下载已完成或不存在，视为已暂停成功
            0
        }
    }
}

fn resume_download_impl(id: i32) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            if d.is_running() {
                return -1;
            }
            RUNTIME.spawn(async move {
                let _ = d.resume_download().await;
            });
            0
        }
        None => -1,
    }
}

fn stop_download_impl(id: i32) -> i32 {
    output_license_once();

    match remove_downloader(id) {
        Some(d) => {
            let result = block_on(async {
                d.stop_download().await
            });
            match result {
                Ok(_) => 0,
                Err(_) => -1,
            }
        }
        None => {
            // 下载已完成或不存在，视为已停止成功
            0
        }
    }
}

fn set_speed_limit_impl(id: i32, speed_limit_bps: u64) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            block_on(async {
                d.config.write().await.speed_limit_bps = speed_limit_bps;
            });
            0
        }
        None => -1,
    }
}

fn set_proxy_impl(id: i32, proxy_url: *const i8) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            let raw_proxy = match read_c_string_bounded(proxy_url, 2048) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("proxy_url 无效: {}", e);
                    return -1;
                }
            };
            let proxy = match raw_proxy {
                Some(raw) => match super::http_downloader::validate_proxy_url(&raw) {
                    Ok(valid) if !valid.is_empty() => Some(valid),
                    Ok(_) => None,
                    Err(e) => {
                        eprintln!("proxy_url 被拒绝: {}", e);
                        return -1;
                    }
                },
                None => None,
            };

            block_on(async {
                d.config.write().await.proxy_url = proxy;
            });
            0
        }
        None => -1,
    }
}

fn set_retry_config_impl(id: i32, max_retries: u32, retry_delay_ms: u64, max_retry_delay_ms: u64) -> i32 {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            block_on(async {
                let mut config = d.config.write().await;
                config.max_retries = max_retries as usize;
                config.retry_delay_ms = retry_delay_ms;
                config.max_retry_delay_ms = max_retry_delay_ms;
            });
            0
        }
        None => -1,
    }
}

fn get_performance_stats_impl(id: i32) -> *mut std::ffi::c_char {
    output_license_once();

    match lookup_downloader(id) {
        Some(d) => {
            let stats = block_on(async {
                d.get_snapshot("").await
            });

            match stats {
                Some(s) => {
                    let json = serde_json::to_string(&s).unwrap_or_default();
                    into_tracked_c_string(json)
                }
                None => into_tracked_c_string("{}".to_string()),
            }
        }
        None => into_tracked_c_string("{}".to_string()),
    }
}

fn free_string_impl(s: *mut std::ffi::c_char) {
    output_license_once();

    if s.is_null() {
        return;
    }
    if !free_tracked_ffi_string(s) {
        // 野指针或重复释放：忽略而不是 UB，避免进程崩溃/堆损坏
        eprintln!("[SECURITY] free_string ignored unknown, tampered, or already-freed pointer {:p}", s);
    }
}


/// 设置主机访问白名单（JSON 字符串数组；null/空字符串表示清空，不限制）
fn set_host_allowlist_impl(id: i32, allowlist_json: *const i8) -> i32 {
    output_license_once();
    let entries: Vec<String> = match read_c_string_bounded(allowlist_json, 64 * 1024) {
        Ok(None) => Vec::new(),
        Ok(Some(raw)) => match serde_json::from_str::<Vec<String>>(&raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("host allowlist JSON 无效: {:?}", e);
                return -1;
            }
        },
        Err(e) => {
            eprintln!("host allowlist 无效: {}", e);
            return -1;
        }
    };
    let parsed = match HostPolicy::from_allowlist(entries) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("host allowlist 被拒绝: {}", e);
            return -1;
        }
    };
    match lookup_downloader(id) {
        Some(d) => {
            block_on(async {
                let mut cfg = d.config.write().await;
                cfg.host_policy.allowlist = parsed.allowlist;
            });
            0
        }
        None => -1,
    }
}

/// 是否禁止访问环回/私网/链路本地等私有地址
fn set_block_private_hosts_impl(id: i32, block_private: bool) -> i32 {
    output_license_once();
    match lookup_downloader(id) {
        Some(d) => {
            block_on(async {
                d.config.write().await.host_policy.block_private = block_private;
            });
            0
        }
        None => -1,
    }
}

/// 设置目标文件已存在时的覆盖策略（0=原子覆盖，1=已存在则失败）
fn set_overwrite_policy_impl(id: i32, policy_code: i32) -> i32 {
    output_license_once();
    let policy = match super::file_utils::OverwritePolicy::from_code(policy_code) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("overwrite policy 无效: {}", e);
            return -1;
        }
    };
    match lookup_downloader(id) {
        Some(d) => {
            block_on(async {
                d.config.write().await.overwrite_policy = policy;
            });
            0
        }
        None => -1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    fn task(url: &str, save_path: &str) -> DownloadTask {
        DownloadTask {
            url: url.to_string(),
            save_path: save_path.to_string(),
            show_name: "test".to_string(),
            id: "1".to_string(),
            headers: HashMap::new(),
        }
    }

    #[test]
    fn test_validate_tasks_rejects_bad_inputs() {
        assert!(validate_tasks(&[]).is_err());
        assert!(validate_tasks(&[task("http://example.com/a", "")]).is_err());
        assert!(validate_tasks(&[task("http://example.com/a\r\nX: y", "/tmp/a")]).is_err());
        assert!(validate_tasks(&[task("http://example.com/a", "/tmp/a\0b")]).is_err());
        let too_many: Vec<DownloadTask> = (0..MAX_TASKS + 1)
            .map(|_| task("http://example.com/a", "/tmp/a"))
            .collect();
        assert!(validate_tasks(&too_many).is_err());
        assert!(validate_tasks(&[task("http://example.com/a", "/tmp/a")]).is_ok());
    }

    #[test]
    fn test_validate_headers_rejects_injection_and_oversize() {
        let mut ok = HashMap::new();
        ok.insert("X-Token".to_string(), "secret".to_string());
        assert!(validate_headers(&ok).is_ok());

        let mut crlf = HashMap::new();
        crlf.insert("X-Test".to_string(), "a\r\nInjected: 1".to_string());
        assert!(validate_headers(&crlf).is_err());

        let mut bad_name = HashMap::new();
        bad_name.insert("Bad Header".to_string(), "v".to_string());
        assert!(validate_headers(&bad_name).is_err());

        let mut long_value = HashMap::new();
        long_value.insert("X-Long".to_string(), "a".repeat(MAX_HEADER_VALUE_LEN + 1));
        assert!(validate_headers(&long_value).is_err());

        let too_many: HashMap<String, String> = (0..MAX_HEADER_COUNT + 1)
            .map(|i| (format!("X-{}", i), "v".to_string()))
            .collect();
        assert!(validate_headers(&too_many).is_err());
    }

    #[test]
    fn test_validate_user_agent() {
        assert!(validate_user_agent("MyUA/1.0").is_ok());
        assert!(validate_user_agent("").is_ok());
        assert!(validate_user_agent("bad\r\nua").is_err());
        assert!(validate_user_agent(&"a".repeat(MAX_USER_AGENT_LEN + 1)).is_err());
    }

    #[test]
    fn test_ffi_rejects_invalid_inputs_without_panicking() {
        let tasks = CString::new(
            r#"[{"url":"http://127.0.0.1:1/x.bin","save_path":"/tmp/tld_ffi_test.bin","show_name":"x","id":"1"}]"#,
        ).unwrap();
        let bad_headers = CString::new(r#"{"X-Test":"a\r\nb"}"#).unwrap();

        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), bad_headers.as_ptr() as *const i8,
        );
        assert_eq!(id, -1, "CRLF 注入 header 应被拒绝");

        let bad_tasks = CString::new(r#"[{"url":"","save_path":"/tmp/x","show_name":"x","id":"1"}]"#).unwrap();
        let id = get_downloader(
            bad_tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert_eq!(id, -1, "空 URL 应被拒绝");

        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        assert_eq!(stop_download(id), 0);
    }

    #[test]
    fn test_read_c_string_bounded_rejects_non_terminated() {
        let buf = [b'a'; 16];
        let res = read_c_string_bounded(buf.as_ptr() as *const i8, 8);
        assert!(res.is_err(), "超过上限且无 NUL 的缓冲区应返回错误");
        let ok = CString::new("hello").unwrap();
        assert_eq!(read_c_string_bounded(ok.as_ptr() as *const i8, 16).unwrap().as_deref(), Some("hello"));
        let empty = CString::new("").unwrap();
        assert!(read_c_string_bounded(empty.as_ptr() as *const i8, 16).unwrap().is_none());
        assert!(read_c_string_bounded(std::ptr::null(), 16).unwrap().is_none());
    }

    #[test]
    fn test_ffi_guard_catches_panic() {
        let value = ffi_guard(42, || -> i32 { panic!("boom") });
        assert_eq!(value, 42);
        assert_eq!(ffi_guard(1, || 7), 7);
    }

    #[test]
    fn test_set_host_allowlist_and_block_private_ffi() {
        let tasks = CString::new(
            r#"[{"url":"http://127.0.0.1:1/x.bin","save_path":"/tmp/tld_ffi_test2.bin","show_name":"x","id":"1"}]"#,
        ).unwrap();
        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        let bad = CString::new(r#"["bad host"]"#).unwrap();
        assert_eq!(set_host_allowlist(id, bad.as_ptr() as *const i8), -1);
        let good = CString::new(r#"["127.0.0.1", "*.example.com"]"#).unwrap();
        assert_eq!(set_host_allowlist(id, good.as_ptr() as *const i8), 0);
        assert_eq!(set_block_private_hosts(id, true), 0);
        assert_eq!(set_block_private_hosts(id, false), 0);
        assert_eq!(set_host_allowlist(id, std::ptr::null()), 0);
        assert_eq!(stop_download(id), 0);
    }

    #[test]
    fn test_set_overwrite_policy_ffi() {
        let tasks = CString::new(
            r#"[{"url":"http://127.0.0.1:1/x.bin","save_path":"/tmp/tld_ffi_test3.bin","show_name":"x","id":"1"}]"#,
        ).unwrap();
        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        assert_eq!(set_overwrite_policy(id, 0), 0);
        assert_eq!(set_overwrite_policy(id, 1), 0);
        assert_eq!(set_overwrite_policy(id, 2), -1);
        assert_eq!(set_overwrite_policy(id, -1), -1);
        assert_eq!(set_overwrite_policy(999_999_999, 0), -1);
        assert_eq!(stop_download(id), 0);
    }

    fn make_test_downloader_json(save_path: &str) -> CString {
        CString::new(format!(
            r#"[{{"url":"http://127.0.0.1:1/never.bin","save_path":"{}","show_name":"x","id":"1"}}]"#,
            save_path
        ))
        .unwrap()
    }

    #[test]
    fn test_handle_registry_detects_double_release_and_use_after_release() {
        let tasks = make_test_downloader_json("/tmp/tld_ffi_registry.bin");
        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        assert_eq!(handle_state(id), "active");

        assert_eq!(stop_download(id), 0);
        assert_eq!(handle_state(id), "retired");

        // 重复释放：保持幂等返回 0，但注册表仍识别为已释放（日志告警）
        assert_eq!(stop_download(id), 0);
        assert_eq!(handle_state(id), "retired");

        // 释放后使用：其他操作应被拒绝，避免误用已释放句柄
        assert_eq!(start_download_id(id), -1);
        assert_eq!(start_multiple_downloads_id(id), -1);
        assert_eq!(set_speed_limit(id, 1024), -1);
        assert_eq!(set_retry_config(id, 1, 1, 1), -1);
        assert_eq!(set_block_private_hosts(id, true), -1);
        assert_eq!(set_overwrite_policy(id, 0), -1);
        assert_eq!(resume_download(id), -1);
        // pause 对不存在句柄保持历史兼容返回 0，并记录 use-after-release 告警
        assert_eq!(pause_download(id), 0);
    }

    #[test]
    fn test_free_string_ignores_double_and_foreign_free() {
        let tasks = make_test_downloader_json("/tmp/tld_ffi_string.bin");
        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        let ptr = get_performance_stats(id);
        assert!(!ptr.is_null());
        free_string(ptr);
        // 重复释放不应崩溃或造成堆破坏（注册表拦截）
        free_string(ptr);

        // 非本库分配的指针不应被 free，原内容保持完好
        let foreign = CString::new("foreign-pointer").unwrap().into_raw();
        free_string(foreign);
        let foreign_back = unsafe { CString::from_raw(foreign) };
        assert_eq!(foreign_back.to_str().unwrap(), "foreign-pointer");
        assert_eq!(stop_download(id), 0);
    }

    #[test]
    fn test_free_string_generation_and_quarantine_resist_address_reuse() {
        let a = into_tracked_c_string("first-value".to_string());
        assert!(is_ffi_string_tracked(a));
        assert!(free_tracked_ffi_string(a));
        let b = into_tracked_c_string("second-value".to_string());
        assert_ne!(a, b, "随机偏移/隔离区应避免旧指针地址立即被复用");
        assert!(is_ffi_string_tracked(b));
        // 旧指针再次释放不得误释放新分配
        assert!(!free_tracked_ffi_string(a));
        assert!(is_ffi_string_tracked(b));
        assert!(free_tracked_ffi_string(b));
        // 不存在的指针被拒绝
        let foreign = std::ffi::CString::new("foreign").unwrap().into_raw();
        assert!(!free_tracked_ffi_string(foreign));
        unsafe { drop(std::ffi::CString::from_raw(foreign)) };
    }

    #[test]
    fn test_concurrent_create_and_destroy() {
        let mut handles = Vec::new();
        for thread_idx in 0..8 {
            handles.push(std::thread::spawn(move || {
                for iter in 0..25 {
                    let path = format!("/tmp/tld_concurrent_{}_{}.bin", thread_idx, iter);
                    let tasks = make_test_downloader_json(&path);
                    let id = get_downloader(
                        tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
                        std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
                    );
                    assert!(id > 0);
                    // 并发 stop 同一句柄验证双重释放防护
                    assert_eq!(stop_download(id), 0);
                    assert_eq!(stop_download(id), 0);
                    assert_eq!(handle_state(id), "retired");
                    assert_eq!(start_download_id(id), -1);
                }
            }));
        }
        for h in handles {
            h.join().expect("并发创建/销毁线程不应 panic");
        }
    }

    static REENTRY_ID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    static REENTRY_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    extern "C" fn reentrant_callback(event: *const std::ffi::c_char, _data: *const std::ffi::c_char) {
        if event.is_null() {
            return;
        }
        let event_str = unsafe { std::ffi::CStr::from_ptr(event) }.to_string_lossy();
        if event_str.contains("\"startOne\"") || event_str.contains("\"start\"") {
            REENTRY_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let id = REENTRY_ID.load(std::sync::atomic::Ordering::SeqCst);
            if id > 0 {
                // 在回调内重入 FFI：修改限速并请求停止
                let _ = set_speed_limit(id, 0);
                let _ = stop_download(id);
            }
        }
    }

    fn spawn_tiny_http_server() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let body = b"hello-reentrancy-body";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        format!("http://{}/file.bin", addr)
    }

    #[test]
    fn test_callback_reentrancy_does_not_deadlock() {
        let _serial = super::super::send_message::CALLBACK_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let url = spawn_tiny_http_server();
        let save = format!("/tmp/tld_reentry_{}.bin", std::process::id());
        let _ = std::fs::remove_file(&save);
        REENTRY_COUNT.store(0, std::sync::atomic::Ordering::SeqCst);
        REENTRY_ID.store(0, std::sync::atomic::Ordering::SeqCst);

        let tasks = CString::new(format!(
            r#"[{{"url":"{}","save_path":"{}","show_name":"x","id":"1"}}]"#,
            url, save
        ))
        .unwrap();
        let cb = reentrant_callback as *const () as usize;
        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, cb, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        REENTRY_ID.store(id, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(start_download_id(id), 0);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while REENTRY_COUNT.load(std::sync::atomic::Ordering::SeqCst) == 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            REENTRY_COUNT.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "回调应被触发并重入 FFI"
        );
        // 回调内 stop 应最终释放句柄
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while handle_state(id) == "active" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(handle_state(id), "retired", "回调内 stop 应完成且不产生死锁");
        let _ = std::fs::remove_file(&save);
    }

    #[test]
    fn test_pause_resume_stop_race_no_deadlock() {
        let tasks = make_test_downloader_json("/tmp/tld_ffi_race.bin");
        let id = get_downloader(
            tasks.as_ptr() as *const i8, 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        assert_eq!(set_retry_config(id, 5, 500, 1000), 0);
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let mut handles = Vec::new();
        for kind in 0..4 {
            let stop_flag = stop_flag.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..30 {
                    if stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    match kind {
                        0 => { let _ = start_download_id(id); }
                        1 => { let _ = pause_download(id); }
                        2 => { let _ = resume_download(id); }
                        _ => { let _ = set_speed_limit(id, 1024); }
                    }
                    std::thread::yield_now();
                }
            }));
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert_eq!(stop_download(id), 0);
        stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        for h in handles {
            h.join().expect("竞态操作线程不应 panic");
        }
        assert_eq!(handle_state(id), "retired");
    }
}

// ── C ABI 导出包装：统一 catch_unwind，保证 panic 不跨越 FFI 边界 ──

#[unsafe(no_mangle)]
pub extern "C" fn start_download(
    tasks_data: *const i8,
    task_count: i32,
    thread_count: i32,
    chunk_size_mb: i32,
    callback: usize,
    use_callback_url: bool,
    user_agent: *const i8,
    remote_callback_url: *const i8,
    use_socket: *const bool,
    is_multiple: *const bool,
    headers_json: *const i8,
) -> i32 {
    ffi_guard(-1, || start_download_impl(
        tasks_data, task_count, thread_count, chunk_size_mb, callback, use_callback_url,
        user_agent, remote_callback_url, use_socket, is_multiple, headers_json,
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn get_downloader(
    tasks_data: *const i8,
    task_count: i32,
    thread_count: i32,
    chunk_size_mb: i32,
    callback: usize,
    use_callback_url: bool,
    user_agent: *const i8,
    remote_callback_url: *const i8,
    use_socket: *const bool,
    headers_json: *const i8,
) -> i32 {
    ffi_guard(-1, || get_downloader_impl(
        tasks_data, task_count, thread_count, chunk_size_mb, callback, use_callback_url,
        user_agent, remote_callback_url, use_socket, headers_json,
    ))
}

#[unsafe(no_mangle)]
pub extern "C" fn start_download_id(id: i32) -> i32 {
    ffi_guard(-1, || start_download_id_impl(id))
}

#[unsafe(no_mangle)]
pub extern "C" fn start_multiple_downloads_id(id: i32) -> i32 {
    ffi_guard(-1, || start_multiple_downloads_id_impl(id))
}

#[unsafe(no_mangle)]
pub extern "C" fn pause_download(id: i32) -> i32 {
    ffi_guard(-1, || pause_download_impl(id))
}

#[unsafe(no_mangle)]
pub extern "C" fn resume_download(id: i32) -> i32 {
    ffi_guard(-1, || resume_download_impl(id))
}

#[unsafe(no_mangle)]
pub extern "C" fn stop_download(id: i32) -> i32 {
    ffi_guard(-1, || stop_download_impl(id))
}

#[unsafe(no_mangle)]
pub extern "C" fn set_speed_limit(id: i32, speed_limit_bps: u64) -> i32 {
    ffi_guard(-1, || set_speed_limit_impl(id, speed_limit_bps))
}

#[unsafe(no_mangle)]
pub extern "C" fn set_proxy(id: i32, proxy_url: *const i8) -> i32 {
    ffi_guard(-1, || set_proxy_impl(id, proxy_url))
}

#[unsafe(no_mangle)]
pub extern "C" fn set_retry_config(id: i32, max_retries: u32, retry_delay_ms: u64, max_retry_delay_ms: u64) -> i32 {
    ffi_guard(-1, || set_retry_config_impl(id, max_retries, retry_delay_ms, max_retry_delay_ms))
}

#[unsafe(no_mangle)]
pub extern "C" fn get_performance_stats(id: i32) -> *mut std::ffi::c_char {
    ffi_guard(std::ptr::null_mut(), || get_performance_stats_impl(id))
}

#[unsafe(no_mangle)]
pub extern "C" fn free_string(s: *mut std::ffi::c_char) {
    ffi_guard((), || free_string_impl(s))
}

#[unsafe(no_mangle)]
pub extern "C" fn set_host_allowlist(id: i32, allowlist_json: *const i8) -> i32 {
    ffi_guard(-1, || set_host_allowlist_impl(id, allowlist_json))
}

#[unsafe(no_mangle)]
pub extern "C" fn set_block_private_hosts(id: i32, block_private: bool) -> i32 {
    ffi_guard(-1, || set_block_private_hosts_impl(id, block_private))
}

#[unsafe(no_mangle)]
pub extern "C" fn set_overwrite_policy(id: i32, policy_code: i32) -> i32 {
    ffi_guard(-1, || set_overwrite_policy_impl(id, policy_code))
}
