use std::collections::HashMap;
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

fn get_downloaders() -> &'static Mutex<HashMap<i32, Arc<HSDownloader>>> {
    static DOWNLOADERS: once_cell::sync::Lazy<Mutex<HashMap<i32, Arc<HSDownloader>>>> =
        once_cell::sync::Lazy::new(|| Mutex::new(HashMap::new()));
    &DOWNLOADERS
}

fn get_downloader_id() -> &'static Mutex<i32> {
    static DOWNLOADER_ID: once_cell::sync::Lazy<Mutex<i32>> =
        once_cell::sync::Lazy::new(|| Mutex::new(0));
    &DOWNLOADER_ID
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

    let downloader_id = {
        let mut id = lock_or_recover(get_downloader_id());
        let next = id.wrapping_add(1);
        *id = if next <= 0 { 1 } else { next };
        *id
    };

    {
        let mut downloaders = lock_or_recover(get_downloaders());
        downloaders.insert(downloader_id, downloader.clone());
    }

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

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
        Some(d) => {
            spawn_run(d, false);
            0
        }
        None => -1,
    }
}

fn start_multiple_downloads_id_impl(id: i32) -> i32 {
    output_license_once();

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
        Some(d) => {
            spawn_run(d, true);
            0
        }
        None => -1,
    }
}

fn pause_download_impl(id: i32) -> i32 {
    output_license_once();

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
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

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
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

    let downloader = {
        let mut downloaders = lock_or_recover(get_downloaders());
        downloaders.remove(&id)
    };

    match downloader {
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

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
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

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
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

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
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

    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };

    match downloader {
        Some(d) => {
            let stats = block_on(async {
                d.get_snapshot("").await
            });

            match stats {
                Some(s) => {
                    let json = serde_json::to_string(&s).unwrap_or_default();
                    let c_string = std::ffi::CString::new(json).unwrap_or_default();
                    c_string.into_raw() as *mut std::ffi::c_char
                }
                None => std::ffi::CString::new("{}").unwrap().into_raw() as *mut std::ffi::c_char,
            }
        }
        None => std::ffi::CString::new("{}").unwrap().into_raw() as *mut std::ffi::c_char,
    }
}

fn free_string_impl(s: *mut std::ffi::c_char) {
    output_license_once();

    if !s.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(s)) };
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
    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };
    match downloader {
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
    let downloader = {
        let downloaders = lock_or_recover(get_downloaders());
        downloaders.get(&id).cloned()
    };
    match downloader {
        Some(d) => {
            block_on(async {
                d.config.write().await.host_policy.block_private = block_private;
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
            tasks.as_ptr(), 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), bad_headers.as_ptr(),
        );
        assert_eq!(id, -1, "CRLF 注入 header 应被拒绝");

        let bad_tasks = CString::new(r#"[{"url":"","save_path":"/tmp/x","show_name":"x","id":"1"}]"#).unwrap();
        let id = get_downloader(
            bad_tasks.as_ptr(), 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert_eq!(id, -1, "空 URL 应被拒绝");

        let id = get_downloader(
            tasks.as_ptr(), 1, 1, 1, 0, false,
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
        assert_eq!(read_c_string_bounded(ok.as_ptr(), 16).unwrap().as_deref(), Some("hello"));
        let empty = CString::new("").unwrap();
        assert!(read_c_string_bounded(empty.as_ptr(), 16).unwrap().is_none());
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
            tasks.as_ptr(), 1, 1, 1, 0, false,
            std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(),
        );
        assert!(id > 0);
        let bad = CString::new(r#"["bad host"]"#).unwrap();
        assert_eq!(set_host_allowlist(id, bad.as_ptr()), -1);
        let good = CString::new(r#"["127.0.0.1", "*.example.com"]"#).unwrap();
        assert_eq!(set_host_allowlist(id, good.as_ptr()), 0);
        assert_eq!(set_block_private_hosts(id, true), 0);
        assert_eq!(set_block_private_hosts(id, false), 0);
        assert_eq!(set_host_allowlist(id, std::ptr::null()), 0);
        assert_eq!(stop_download(id), 0);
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
