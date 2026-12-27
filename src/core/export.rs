use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use super::downloader::{HSDownloader, DownloadTask, DownloadConfig, Event, EventType, UA};
use super::send_message::send_message;
use super::license_output::output_license_once;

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

fn read_c_string(ptr: *const i8) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let c_str = unsafe { std::ffi::CStr::from_ptr(ptr as *const u8 as *const std::ffi::c_char) };
    match c_str.to_str() {
        Ok(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

fn normalize_thread_count(thread_count: i32) -> usize {
    if thread_count <= 0 {
        num_cpus::get() * 2
    } else {
        thread_count as usize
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
    output_license_once();

    if tasks_data.is_null() || task_count <= 0 {
        eprintln!("无效参数: tasks_data={:?}, task_count={}", tasks_data, task_count);
        return -1;
    }

    let tasks_str = unsafe { std::ffi::CStr::from_ptr(tasks_data as *const u8 as *const std::ffi::c_char) };
    let tasks_json = match tasks_str.to_str() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("转换任务数据失败: {:?}", e);
            return -1;
        }
    };

    let tasks: Vec<DownloadTask> = match serde_json::from_str(tasks_json) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("解析任务数据失败: {:?}", e);
            return -1;
        }
    };

    let callback_url = read_c_string(remote_callback_url);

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

    let global_headers = if !headers_json.is_null() {
        let headers_str = unsafe { std::ffi::CStr::from_ptr(headers_json as *const u8 as *const std::ffi::c_char) };
        match headers_str.to_str() {
            Ok(s) if !s.is_empty() => {
                serde_json::from_str::<std::collections::HashMap<String, String>>(s).unwrap_or_default()
            }
            _ => std::collections::HashMap::new(),
        }
    } else {
        std::collections::HashMap::new()
    };

    let ua = read_c_string(user_agent).unwrap_or_else(|| UA.to_string());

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

    let downloader = Arc::new(HSDownloader::new(config));

    let downloader_id = {
        let mut id = get_downloader_id().lock().unwrap();
        *id += 1;
        *id
    };

    {
        let mut downloaders = get_downloaders().lock().unwrap();
        downloaders.insert(downloader_id, downloader.clone());
    }

    spawn_run(downloader, is_multiple_val);

    downloader_id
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
    output_license_once();

    if tasks_data.is_null() || task_count <= 0 {
        return -1;
    }

    let tasks_str = unsafe { std::ffi::CStr::from_ptr(tasks_data as *const u8 as *const std::ffi::c_char) };
    let tasks_json = match tasks_str.to_str() {
        Ok(s) => s,
        Err(_) => return -1,
    };

    let tasks: Vec<DownloadTask> = match serde_json::from_str(tasks_json) {
        Ok(t) => t,
        Err(_) => return -1,
    };

    let callback_url = read_c_string(remote_callback_url);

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

    let global_headers = if !headers_json.is_null() {
        let headers_str = unsafe { std::ffi::CStr::from_ptr(headers_json as *const u8 as *const std::ffi::c_char) };
        match headers_str.to_str() {
            Ok(s) if !s.is_empty() => {
                serde_json::from_str::<std::collections::HashMap<String, String>>(s).unwrap_or_default()
            }
            _ => std::collections::HashMap::new(),
        }
    } else {
        std::collections::HashMap::new()
    };

    let ua = read_c_string(user_agent).unwrap_or_else(|| UA.to_string());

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

    let downloader = Arc::new(HSDownloader::new(config));

    let downloader_id = {
        let mut id = get_downloader_id().lock().unwrap();
        *id += 1;
        *id
    };

    {
        let mut downloaders = get_downloaders().lock().unwrap();
        downloaders.insert(downloader_id, downloader);
    }

    downloader_id
}

#[unsafe(no_mangle)]
pub extern "C" fn start_download_id(id: i32) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

    match downloader {
        Some(d) => {
            spawn_run(d, false);
            0
        }
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn start_multiple_downloads_id(id: i32) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

    match downloader {
        Some(d) => {
            spawn_run(d, true);
            0
        }
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pause_download(id: i32) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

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

#[unsafe(no_mangle)]
pub extern "C" fn resume_download(id: i32) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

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

#[unsafe(no_mangle)]
pub extern "C" fn stop_download(id: i32) -> i32 {
    output_license_once();

    let mut downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.remove(&id);
    drop(downloaders);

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

#[unsafe(no_mangle)]
pub extern "C" fn set_speed_limit(id: i32, speed_limit_bps: u64) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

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

#[unsafe(no_mangle)]
pub extern "C" fn set_proxy(id: i32, proxy_url: *const i8) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

    match downloader {
        Some(d) => {
            let proxy = read_c_string(proxy_url);

            block_on(async {
                d.config.write().await.proxy_url = proxy;
            });
            0
        }
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn set_retry_config(id: i32, max_retries: u32, retry_delay_ms: u64, max_retry_delay_ms: u64) -> i32 {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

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

#[unsafe(no_mangle)]
pub extern "C" fn get_performance_stats(id: i32) -> *mut std::ffi::c_char {
    output_license_once();

    let downloaders = get_downloaders().lock().unwrap();
    let downloader = downloaders.get(&id).cloned();
    drop(downloaders);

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

#[unsafe(no_mangle)]
pub extern "C" fn free_string(s: *mut std::ffi::c_char) {
    output_license_once();

    if !s.is_null() {
        unsafe { drop(std::ffi::CString::from_raw(s)) };
    }
}
