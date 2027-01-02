// Android 平台的 JNI 导出函数
// 只有在编译 Android 版本时才会包含此模块

#[cfg(feature = "android")]
use jni::EnvUnowned;
#[cfg(feature = "android")]
use jni::objects::JClass;
#[cfg(feature = "android")]
use jni::sys::{jint, jboolean};
#[cfg(feature = "android")]
use std::sync::Arc;
#[cfg(feature = "android")]
use std::collections::HashMap;

#[cfg(feature = "android")]
use super::downloader::{HSDownloader, DownloadTask, DownloadConfig, Event, EventType, UA};
#[cfg(feature = "android")]
use super::send_message::send_message;

#[cfg(feature = "android")]
fn normalize_thread_count(thread_count: jint) -> usize {
    if thread_count <= 0 { (num_cpus::get() * 2).min(1024) } else { (thread_count as usize).min(1024) }
}

#[cfg(feature = "android")]
fn normalize_chunk_size_mb(chunk_size_mb: jint) -> usize {
    if chunk_size_mb <= 0 { 10 } else { chunk_size_mb as usize }
}

#[cfg(feature = "android")]
fn spawn_run(downloader: Arc<HSDownloader>, multiple: bool) {
    super::export::runtime_handle().spawn(async move {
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

/// 从 JString 获取 String (jni 0.22 新 API)
/// 使用 with_env + into_outcome 获取 Env 引用来调用 get_string
#[cfg(feature = "android")]
use jni::Outcome;

#[cfg(feature = "android")]
fn jstring_to_string(env: &mut EnvUnowned<'_>, jstr: &jni::objects::JString<'_>) -> Option<String> {
    let raw_ptr = jstr.as_raw();
    let outcome = env.with_env(|e: &mut jni::Env<'_>| -> Result<String, jni::errors::Error> {
        let read_result = {
            let java_str = e.get_string(jstr);
            java_str.map(|s| s.to_string())
        };
        // 显式释放入参的局部引用，避免在单次 JNI 调用中累积本地引用
        let raw_obj = unsafe { jni::objects::JObject::from_raw(e, raw_ptr) };
        e.delete_local_ref(raw_obj);
        // 异常检查：清理并记录 JVM 侧异常，避免异常状态污染后续 JNI 调用
        match read_result {
            Ok(s) => {
                if e.exception_check() {
                    eprintln!("[SECURITY] JNI pending exception after get_string, clearing");
                    e.exception_clear();
                    Err(jni::errors::Error::JavaException)
                } else {
                    Ok(s)
                }
            }
            Err(err) => {
                if e.exception_check() {
                    eprintln!("[SECURITY] JNI exception while reading jstring: {:?}", err);
                    e.exception_clear();
                }
                Err(err)
            }
        }
    });
    match outcome.into_outcome() {
        Outcome::Ok(s) => Some(s),
        Outcome::Err(err) => {
            eprintln!("[SECURITY] JNI jstring 转换失败: {:?}", err);
            None
        }
        Outcome::Panic(_) => {
            eprintln!("[SECURITY] JNI jstring 转换发生 panic");
            None
        }
    }
}

/// JNI 函数: 启动下载任务
///
/// 参数说明:
/// - env: JNI 环境
/// - _class: Java 类对象
/// - tasks_json: 下载任务的 JSON 字符串
/// - thread_count: 下载线程数
/// - chunk_size_mb: 分块大小 (MB)
/// - use_callback_url: 是否使用回调 URL
/// - callback_url: 回调 URL 地址
/// - use_socket: 是否使用 Socket
/// - is_multiple: 是否为多任务下载
///
/// 返回值: 下载器 ID，失败返回 -1
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_startDownload_impl<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass,
    tasks_json: jni::objects::JString<'local>,
    thread_count: jint,
    chunk_size_mb: jint,
    use_callback_url: jboolean,
    callback_url: jni::objects::JString<'local>,
    use_socket: jboolean,
    is_multiple: jboolean,
) -> jint {
    // 转换 JSON 字符串
    let tasks_str: String = match jstring_to_string(&mut env, &tasks_json) {
        Some(s) => s,
        None => return -1,
    };
    if tasks_str.len() > super::export::MAX_TASKS_JSON_BYTES {
        eprintln!("任务数据过大: {} bytes", tasks_str.len());
        return -1;
    }

    let tasks_json_str = tasks_str;

    // 解析任务
    let tasks: Vec<DownloadTask> = match serde_json::from_str(&tasks_json_str) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("解析任务数据失败: {:?}", e);
            return -1;
        }
    };
    if let Err(e) = super::export::validate_tasks(&tasks) {
        eprintln!("任务数据无效: {}", e);
        return -1;
    }

    // 获取回调 URL
    let cb_url = if use_callback_url != jni::sys::JNI_FALSE {
        match jstring_to_string(&mut env, &callback_url) {
            Some(url) if !url.is_empty() => {
                if url.len() > super::export::MAX_CALLBACK_URL_LEN || url.chars().any(|c| c.is_control()) {
                    eprintln!("回调 URL 无效");
                    return -1;
                }
                Some(url)
            }
            _ => return -1,
        }
    } else {
        None
    };

    let config = DownloadConfig::new(
        tasks,
        normalize_thread_count(thread_count),
        normalize_chunk_size_mb(chunk_size_mb),
        None,
        use_callback_url != jni::sys::JNI_FALSE,
        cb_url,
        if use_socket != jni::sys::JNI_FALSE { Some(true) } else { Some(false) },
        UA.to_string(),
        std::collections::HashMap::new(),
    );

    let downloader = Arc::new(HSDownloader::new(config));
    let downloader_id = super::export::register_downloader(downloader.clone());
    spawn_run(downloader, is_multiple != jni::sys::JNI_FALSE);
    downloader_id
}

/// JNI 函数: 创建下载器但不立即启动
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_getDownloader_impl<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass,
    tasks_json: jni::objects::JString<'local>,
    thread_count: jint,
    chunk_size_mb: jint,
    use_callback_url: jboolean,
    callback_url: jni::objects::JString<'local>,
    use_socket: jboolean,
) -> jint {
    let tasks_str: String = match jstring_to_string(&mut env, &tasks_json) {
        Some(s) => s,
        None => return -1,
    };
    if tasks_str.len() > super::export::MAX_TASKS_JSON_BYTES {
        eprintln!("任务数据过大: {} bytes", tasks_str.len());
        return -1;
    }

    let tasks_json_str = tasks_str;

    let tasks: Vec<DownloadTask> = match serde_json::from_str(&tasks_json_str) {
        Ok(t) => t,
        Err(_) => return -1,
    };
    if let Err(e) = super::export::validate_tasks(&tasks) {
        eprintln!("任务数据无效: {}", e);
        return -1;
    }

    let cb_url = if use_callback_url != jni::sys::JNI_FALSE {
        match jstring_to_string(&mut env, &callback_url) {
            Some(url) if !url.is_empty() => {
                if url.len() > super::export::MAX_CALLBACK_URL_LEN || url.chars().any(|c| c.is_control()) {
                    eprintln!("回调 URL 无效");
                    return -1;
                }
                Some(url)
            }
            _ => return -1,
        }
    } else {
        None
    };

    let config = DownloadConfig::new(
        tasks,
        normalize_thread_count(thread_count),
        normalize_chunk_size_mb(chunk_size_mb),
        None,
        use_callback_url != jni::sys::JNI_FALSE,
        cb_url,
        if use_socket != jni::sys::JNI_FALSE { Some(true) } else { Some(false) },
        UA.to_string(),
        std::collections::HashMap::new(),
    );

    let downloader = Arc::new(HSDownloader::new(config));
    super::export::register_downloader(downloader)
}

/// JNI 函数: 启动指定 ID 的下载
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_startDownloadById_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    match super::export::lookup_downloader(id) {
        Some(d) => {
            spawn_run(d, false);
            0
        }
        None => -1,
    }
}

/// JNI 函数: 启动指定 ID 的多任务下载
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_startMultipleDownloadsById_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    match super::export::lookup_downloader(id) {
        Some(d) => {
            spawn_run(d, true);
            0
        }
        None => -1,
    }
}

/// JNI 函数: 暂停下载
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_pauseDownload_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    match super::export::lookup_downloader(id) {
        Some(d) => {
            super::export::block_on(async {
                d.pause_download().await;
            });
            0
        }
        None => {
            0
        }
    }
}

/// JNI 函数: 恢复下载
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_resumeDownload_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    match super::export::lookup_downloader(id) {
        Some(d) => {
            if d.is_running() {
                return -1;
            }
            super::export::runtime_handle().spawn(async move {
                let _ = d.resume_download().await;
            });
            0
        }
        None => -1,
    }
}

/// JNI 函数: 停止下载
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_stopDownload_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    match super::export::remove_downloader(id) {
        Some(d) => {
            let result = super::export::block_on(async {
                d.stop_download().await
            });
            match result {
                Ok(_) => 0,
                Err(_) => -1,
            }
        }
        None => {
            0
        }
    }
}

/// JNI 函数: 设置限速（字节/秒，0 表示不限速）
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_setSpeedLimit_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    speed_limit_bps: jni::sys::jlong,
) -> jint {
    if speed_limit_bps < 0 {
        return -1;
    }
    match super::export::lookup_downloader(id) {
        Some(d) => {
            super::export::block_on(async {
                d.config.write().await.speed_limit_bps = speed_limit_bps as u64;
            });
            0
        }
        None => -1,
    }
}

/// JNI 函数: 设置代理（仅允许 http/https，空串清除代理）
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_setProxy_impl<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    proxy_url: jni::objects::JString<'local>,
) -> jint {
    let raw = jstring_to_string(&mut env, &proxy_url);
    let proxy = match raw {
        Some(s) if !s.trim().is_empty() => match super::http_downloader::validate_proxy_url(&s) {
            Ok(valid) if !valid.is_empty() => Some(valid),
            Ok(_) => None,
            Err(e) => {
                eprintln!("JNI proxy_url 被拒绝: {}", e);
                return -1;
            }
        },
        _ => None,
    };
    match super::export::lookup_downloader(id) {
        Some(d) => {
            super::export::block_on(async {
                d.config.write().await.proxy_url = proxy;
            });
            0
        }
        None => -1,
    }
}

/// JNI 函数: 设置重试参数
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_setRetryConfig_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    max_retries: jint,
    retry_delay_ms: jni::sys::jlong,
    max_retry_delay_ms: jni::sys::jlong,
) -> jint {
    if max_retries < 0 || retry_delay_ms < 0 || max_retry_delay_ms < 0 {
        return -1;
    }
    match super::export::lookup_downloader(id) {
        Some(d) => {
            super::export::block_on(async {
                let mut config = d.config.write().await;
                config.max_retries = max_retries as usize;
                config.retry_delay_ms = retry_delay_ms as u64;
                config.max_retry_delay_ms = max_retry_delay_ms as u64;
            });
            0
        }
        None => -1,
    }
}

/// JNI 函数: 设置主机访问白名单（JSON 字符串数组；空/nulla 表示清空）
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_setHostAllowlist_impl<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    allowlist_json: jni::objects::JString<'local>,
) -> jint {
    let entries: Vec<String> = match jstring_to_string(&mut env, &allowlist_json) {
        None => Vec::new(),
        Some(raw) if raw.trim().is_empty() => Vec::new(),
        Some(raw) => match serde_json::from_str::<Vec<String>>(&raw) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("JNI host allowlist JSON 无效: {:?}", e);
                return -1;
            }
        },
    };
    let parsed = match super::downloader::HostPolicy::from_allowlist(entries) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("JNI host allowlist 被拒绝: {}", e);
            return -1;
        }
    };
    match super::export::lookup_downloader(id) {
        Some(d) => {
            super::export::block_on(async {
                let mut cfg = d.config.write().await;
                cfg.host_policy.allowlist = parsed.allowlist;
            });
            0
        }
        None => -1,
    }
}

/// JNI 函数: 是否禁止访问环回/私网/链路本地等私有地址
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_setBlockPrivateHosts_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    block_private: jboolean,
) -> jint {
    match super::export::lookup_downloader(id) {
        Some(d) => {
            let flag = block_private != jni::sys::JNI_FALSE;
            super::export::block_on(async {
                d.config.write().await.host_policy.block_private = flag;
            });
            0
        }
        None => -1,
    }
}

/// JNI 函数: 设置覆盖策略（0=原子覆盖，1=已存在则失败）
#[cfg(feature = "android")]
fn Java_com_tthsd_TTHSDLibrary_setOverwritePolicy_impl<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    policy_code: jint,
) -> jint {
    let policy = match super::file_utils::OverwritePolicy::from_code(policy_code) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("JNI overwrite policy 无效: {}", e);
            return -1;
        }
    };
    match super::export::lookup_downloader(id) {
        Some(d) => {
            super::export::block_on(async {
                d.config.write().await.overwrite_policy = policy;
            });
            0
        }
        None => -1,
    }
}

// ── JNI 导出包装：统一 catch_unwind，保证 panic 不跨越 JNI 边界 ──

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_startDownload<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    tasks_json: jni::objects::JString<'local>,
    thread_count: jint,
    chunk_size_mb: jint,
    use_callback_url: jboolean,
    callback_url: jni::objects::JString<'local>,
    use_socket: jboolean,
    is_multiple: jboolean,
) -> jint {
    super::export::ffi_guard(-1, || {
        Java_com_tthsd_TTHSDLibrary_startDownload_impl(
            env, _class, tasks_json, thread_count, chunk_size_mb,
            use_callback_url, callback_url, use_socket, is_multiple,
        )
    })
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_getDownloader<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    tasks_json: jni::objects::JString<'local>,
    thread_count: jint,
    chunk_size_mb: jint,
    use_callback_url: jboolean,
    callback_url: jni::objects::JString<'local>,
    use_socket: jboolean,
) -> jint {
    super::export::ffi_guard(-1, || {
        Java_com_tthsd_TTHSDLibrary_getDownloader_impl(
            env, _class, tasks_json, thread_count, chunk_size_mb,
            use_callback_url, callback_url, use_socket,
        )
    })
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_startDownloadById<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_startDownloadById_impl(_env, _class, id))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_startMultipleDownloadsById<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_startMultipleDownloadsById_impl(_env, _class, id))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_pauseDownload<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_pauseDownload_impl(_env, _class, id))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_resumeDownload<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_resumeDownload_impl(_env, _class, id))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_stopDownload<'local>(
    _env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_stopDownload_impl(_env, _class, id))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_setSpeedLimit<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    speed_limit_bps: jni::sys::jlong,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_setSpeedLimit_impl(env, _class, id, speed_limit_bps))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_setProxy<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    proxy_url: jni::objects::JString<'local>,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_setProxy_impl(env, _class, id, proxy_url))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_setRetryConfig<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    max_retries: jint,
    retry_delay_ms: jni::sys::jlong,
    max_retry_delay_ms: jni::sys::jlong,
) -> jint {
    super::export::ffi_guard(-1, || {
        Java_com_tthsd_TTHSDLibrary_setRetryConfig_impl(env, _class, id, max_retries, retry_delay_ms, max_retry_delay_ms)
    })
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_setHostAllowlist<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    allowlist_json: jni::objects::JString<'local>,
) -> jint {
    super::export::ffi_guard(-1, || Java_com_tthsd_TTHSDLibrary_setHostAllowlist_impl(env, _class, id, allowlist_json))
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_setBlockPrivateHosts<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    block_private: jboolean,
) -> jint {
    super::export::ffi_guard(-1, || {
        Java_com_tthsd_TTHSDLibrary_setBlockPrivateHosts_impl(env, _class, id, block_private)
    })
}

#[cfg(feature = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn Java_com_tthsd_TTHSDLibrary_setOverwritePolicy<'local>(
    env: EnvUnowned<'local>,
    _class: JClass,
    id: jint,
    policy_code: jint,
) -> jint {
    super::export::ffi_guard(-1, || {
        Java_com_tthsd_TTHSDLibrary_setOverwritePolicy_impl(env, _class, id, policy_code)
    })
}
