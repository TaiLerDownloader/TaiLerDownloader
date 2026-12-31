# TaiLerDownloader 安全与质量最终合并报告

- 日期：2026-12-31
- 仓库：`xiaohuihuib/TaiLerDownloader`（fork，上游只读），分支 `main`
- 当前基线：`43621dd`（已 fetch 确认与 `origin/main` 一致）
- 关键提交：
  - `0fcc0e4` — P1/P2 内核与测试修复（协议路由、落盘原子性、HostPolicy、回调队列、限速统计、JNI 导出、测试真实性）
  - `8a70b3c` — 回调重连唤醒竞态修复与确定性测试等待
  - `9641c57` — CI 并发取消策略与移除 Apple 矩阵串行限制
  - `43621dd` — Apple 构建拆分为独立 workflow + `apple-gate`（cancelled 容忍 / failure 阻断）
- 约束：未提交 `Cargo.lock`、未新增分支、上游仓库只读。

---

## 一、内核 / FFI 与并发复审

| # | 问题 | 状态 | 结论与原因 | 代码位置 | 回归测试 |
|---|---|---|---|---|---|
| 1 | 多任务协议路由固定取 `tasks[0]`，混合协议批次（HTTP + `.meta4` + FTP）路由错误 | **已修复** | 改为按任务 URL 选择下载器；`.meta4` 不再被保存为原始 XML | `src/core/get_downloader.rs::get_downloader_for_task`、`src/core/downloader.rs::download_task` | `test_get_downloader_for_task_routes_per_task`、`test_sequential_mixed_batch_routes_each_task`、`test_parallel_mixed_batch_routes_each_task` |
| 2 | HTTP 分片/断点续传直接写最终路径，覆盖时先截断、失败破坏旧文件并残留半成品 | **已修复** | 统一随机 staging 临时文件 + 完成时原子 rename/hard_link；`OverwritePolicy` 明确覆盖语义 | `src/core/http_downloader.rs::download`、`src/core/file_utils.rs::StagedFile`/`commit_staging_file_sync` | `test_overwrite_failure_does_not_destroy_existing_file`、`test_staging_commit_is_atomic_and_permissions_are_0600`、`test_staging_paths_random_and_exclusive_reopen_resume` |
| 3 | FailIfExists 首次创建 partial 后 pause/resume/retry 永久报 `Target file already exists` | **已修复** | `FailIfExists` 只校验最终目标，续传/重试复用随机 staging 文件与区间 | `src/core/file_utils.rs::check_target_for_write`、`src/core/http_downloader.rs`（`active_staging`/`from_existing`） | `test_fail_if_exists_pause_resume_and_retry_compatible`、`test_fail_if_exists_commit_does_not_overwrite_existing` |
| 4 | staging 临时文件名可预测，未使用 `O_EXCL` | **已修复** | 随机 128-bit 令牌路径 + `create_new`（`O_EXCL`）+ `O_NOFOLLOW`/0600 | `src/core/file_utils.rs::random_token`/`staging_path`/`open_exclusive_staging` | `test_staging_paths_random_and_exclusive_reopen_resume` |
| 5 | 代理路径绕过 DNS rebinding 防护 | **已修复（以拒绝组合方式）** | `block_private` 与代理同时启用时 fail-closed 拒绝，避免目标解析落入代理侧无法校验；代价是该组合不可用（见残余边界） | `src/core/http_downloader.rs::get_client_with_policy` | `test_proxy_with_block_private_is_rejected` |
| 6 | `validate_url` DNS 解析失败 fail-open | **已修复** | 解析错误返回错误（fail-closed） | `src/core/downloader.rs::HostPolicy::validate_url` | `test_validate_url_dns_failure_is_fail_closed` |
| 7 | 私网 IP 段判定遗漏（IPv6 ULA/link-local 之外、NAT64/6to4/文档网段等） | **已修复** | 补充 `0/8`、TEST-NET-1/2/3、`192.88.99/24`、`240/4`、IPv6 site-local、IPv4-compatible、NAT64、6to4 等 | `src/core/downloader.rs::HostPolicy::is_private_ip` | `test_host_policy_block_private`（含 6to4/NAT64/240.0.0.1 等断言） |
| 8 | SFTP 预校验与 russh 内部二次解析存在 TOCTOU | **已修复（代码与编译验证）** | 使用 `resolve_checked` 固定 `SocketAddr`，`TcpStream` 直连后 `russh::client::connect_stream`；无真实 SFTP 服务器回归用例 | `src/core/sftp_downloader.rs`（连接段） | `test_host_policy_block_private`、`cargo check`；无真实 SFTP 集成测试（边界） |
| 9 | WebSocket 回调预校验与库内二次解析 TOCTOU | **已修复** | 固定解析结果并连接校验过的 `SocketAddr`，TLS 仍按 URL 主机做 SNI 校验 | `src/core/websocket_client.rs::connect` | `test_websocket_callback_applies_host_policy` |
| 10 | Torrent 完全绕过主机策略与代理 | **部分修复，留有明确边界** | `.torrent` 元数据改由本库 HTTP 客户端抓取（走策略/代理/重定向校验），magnet tracker 校验 host；`block_private`/白名单/代理下 Peer 不可约束时 fail-closed 拒绝；默认策略下 Peer/DHT 仍不受约束（协议本身无法用 HTTP 策略限制） | `src/core/torrent_downloader.rs::validate_magnet_trackers`、`download`/`download_with_session` | `test_magnet_trackers_enforce_host_policy`、`test_torrent_rejects_restrictive_host_policy`、`test_torrent_dispatch_reaches_torrent_downloader` |
| 11 | HTTP/3 忽略代理且未纳入主机策略 | **已修复，留有边界** | 配置代理时跳过 H3 探测并回退 HTTP；QUIC 使用 `resolve_checked` 固定解析地址并纳入策略；仍依赖系统 DNS 一次解析（见残余风险） | `src/core/get_downloader.rs`（H3 probe）、`src/core/http3_downloader.rs::download_h3` | `test_http3_skips_when_proxy_configured`、`test_http3_endpoint_and_fallback_to_http` |
| 12 | WebSocket/Socket 回调建连前关键事件被丢弃、不重放 | **已修复** | 改为 FIFO 队列：建连前入队、连接后按序重放；关键事件不丢 | `src/core/websocket_client.rs`、`src/core/socket_client.rs`（`run_loop`/`send_message`） | `test_socket_queues_before_connect_and_replays_in_order`、`test_websocket_queues_before_connect_and_replays_in_order` |
| 13 | broadcast `Lagged` 会跳过事件 | **已修复** | 弃用 broadcast，改为有界 FIFO 队列（非关键事件可背压丢弃，关键事件始终排队） | `src/core/websocket_client.rs`、`src/core/socket_client.rs` | `test_socket_queues_before_connect_and_replays_in_order`、`test_socket_reconnects_after_write_failure_and_delivers_critical` |
| 14 | 写失败后写循环永久退出不重连；唤醒丢失与关闭/重连交叉竞态 | **已修复** | `notify_one` 保存许可、独立 `done_notify`、`connect` 与 `done` 竞争、关闭后丢弃新连接、失败消息放回队首 + 有界退避重连（上限 5s） | `src/core/socket_client.rs`、`src/core/websocket_client.rs`（`run_loop`/`sleep_or_done`/`close`） | `test_socket_reconnects_after_write_failure_and_delivers_critical`（确定性故障注入） |
| 15 | 全局单回调分发线程，一回调阻塞阻塞所有下载器；关键事件队列无界 | **已修复，留有边界** | 按回调键隔离独立 worker（上限 64，超出共享 overflow）；关键事件用信号量背压且有界不丢；非关键事件 4096 上限丢弃 | `src/core/send_message.rs::CallbackWorker`/`worker_for_key`/`send_message` | `test_blocking_callback_does_not_head_of_line_block_other_callbacks`、`test_slow_callback_backpressure_keeps_critical_events`、`test_slow_callback_does_not_block_download_and_keeps_critical_events` |
| 16 | 运行中 `set_speed_limit` 不生效 | **已修复** | 限速等待分片并实时重读配置，改 0/调大立即生效 | `src/core/downloader.rs::RateLimiter::throttle` | `test_rate_limiter_reacts_to_runtime_limit_change`、`test_runtime_speed_limit_change_takes_effect` |
| 17 | 单流重试后 `total_bytes` 超过总大小 | **已修复** | 失败尝试回滚本次统计字节（`total_bytes_snapshot`/`subtract_bytes`） | `src/core/http_downloader.rs`（单流失败回滚）、`src/core/performance_monitor.rs::subtract_bytes` | `test_get_stats`、`test_15_performance_stats_isolated_per_downloader`、`test_fail_if_exists_pause_resume_and_retry_compatible`（重试路径） |
| 18 | 分片 512KB 批量上报，慢速下载长期显示 0 进度 | **已修复** | 分片 worker 增加 200ms 定时 `flush_pending` | `src/core/http_downloader.rs::download_chunk_dynamic` | `test_slow_download_reports_nonzero_progress_updates` |
| 19 | 30s stall 在有数据但慢速限速时误报 | **已修复** | 限速等待期间标记 `throttling`，watcher 跳过 stall 判定并在处理数据后刷新 `last_read` | `src/core/http_downloader.rs`（stall watcher/throttle 段） | `test_13_stall_timeout_detected`、`test_runtime_speed_limit_change_takes_effect` |
| 20 | Metalink 仅 sha1 哈希被判失败 | **已修复** | 新增本地 SHA-1 实现，按声明类型校验 `sha1`/`sha-1` | `src/core/metalink_downloader.rs::Sha1`/`verify_hashes` | `test_sha1_matches_known_vectors_and_metalink_verify` |
| 21 | `start_download` 顺序执行语义未实现 | **已修复** | 非 multiple 模式单任务内顺序遍历任务；resume 继承首次模式 | `src/core/downloader.rs::start_run`、`last_multiple` | `test_sequential_mixed_batch_routes_each_task`、`test_05_pause_resume_async_and_continue` |
| 22 | 后缀优先路由误伤 FTP/SFTP | **已修复** | 仅 HTTP(S) 应用 `.meta4/.metalink/.torrent` 后缀路由 | `src/core/get_downloader.rs::detect_scheme` | `test_suffix_routing_only_applies_to_http`、`test_ftp_suffix_torrent_is_not_hijacked_by_torrent_router`、`test_sftp_suffix_meta4_is_not_hijacked_by_metalink_router` |
| 23 | WS 回调 URL 的 query 被破坏 | **已修复** | 通过 `Url::set_path` 规范化拼接 `/websocket`，保留 query/fragment | `src/core/websocket_client.rs::normalize_websocket_url` | `test_normalize_websocket_url_preserves_query` |
| 24 | HEAD 探测保留用户 `Range` | **已修复** | `get_file_size` 与 H3 probe 的 HEAD 请求移除 `Range` | `src/core/http_downloader.rs`、`src/core/get_downloader.rs` | `test_06_07_user_agent_and_headers_for_head_and_get`、`test_custom_range_header_cannot_corrupt_chunked_download` |
| 25 | Torrent `total==0` 死循环 | **已修复** | 使用 `stats.finished` 判断完成，并检查 `stats.error` | `src/core/torrent_downloader.rs`（完成判定） | 代码路径修复；无本地真实 BT 回归（受网络/协议限制） |
| 26 | Android JNI 未导出新增安全与限速 API | **已修复（仅编译验证）** | 新增导出 `setSpeedLimit`/`setProxy`/`setRetryConfig`/`setHostAllowlist`/`setBlockPrivateHosts`/`setOverwritePolicy`，共用注册表与 `ffi_guard`，原 7 个签名不变 | `src/core/android_export.rs` | `cargo check --features android` 通过；JNI 仅在真机/模拟器运行验证（残余风险） |
| 27 | `free_string` 只比对指针值，可被分配器地址复用击穿 | **已修复** | 分配带随机 magic 头 + 随机前缀偏移，释放后地址进入隔离区；校验 magic 后才释放 | `src/core/export.rs::into_tracked_c_string`/`free_tracked_ffi_string` | `test_free_string_generation_and_quarantine_resist_address_reuse`、`test_free_string_ignores_double_and_foreign_free` |
| 28 | 下载完成后再 `resume_download` 重复发 `end` | **已修复** | resume 后无剩余任务时直接清理状态返回，不重发 Start/End | `src/core/downloader.rs::start_run` | `test_resume_after_completion_does_not_duplicate_end` |
| 29 | 前序 FFI/并发加固：输入上限、panic 兜底、有界字符串扫描、句柄注册表、重定向剥离请求头、拒绝 `https→http`/`file:`、SFTP 严格 known_hosts、STOP 竞态 | **已修复** | 已在 `e302fa4` 及本轮回调/并发修复中落盘，FFI 符号与调用方兼容 | `src/core/export.rs`、`src/core/downloader.rs`、`src/core/http_downloader.rs`、`src/core/sftp_downloader.rs` | `test_handle_registry_detects_double_release_and_use_after_release`、`test_callback_reentrancy_does_not_deadlock`、`test_pause_resume_stop_race_no_deadlock`、`test_cross_origin_redirect_strips_custom_headers`、`test_redirect_to_file_scheme_rejected`、`test_ftps_scheme_rejected_to_avoid_plaintext_downgrade` |

---

## 二、独立测试与稳定性复审

| # | 问题 | 状态 | 结论与原因 | 代码/测试位置 | 回归测试 |
|---|---|---|---|---|---|
| 1 | `test_11_http3_endpoint_and_fallback_to_http` 用 `http://` 从未进入 H3（假绿） | **已修复** | 改为断言实际行为：明文 `http://` + `Alt-Svc` 不进入 QUIC、快速成功且无错误事件；不再宣称验证了 H3 回退 | `test/integration/test_bugfix_regressions.py::test_11_http3_endpoint_and_fallback_to_http` | 同名测试（断言耗时 <3s、无错误、MD5 正确） |
| 2 | `test_protocol_dispatch` 只校验 `ID>0` | **已修复** | 改为真实下载/拒绝行为断言；新增 `.torrent`/magnet 路由到 Torrent、FTP/SFTP 后缀、ED2K、gopher 回退、混合批次测试 | `test/integration/test_protocol_dispatch.py` | `TestProtocolDispatch::*`、`TestMixedProtocolBatch::*` |
| 3 | 协议路由单测是 Python 逻辑副本，未跑真实 DLL | **已修复** | 重写为真实 DLL 行为测试（HTTP/Metalink 成功、FTP/SFTP/ED2K/未知 scheme 观测） | `test/unit/test_protocol_routing.py` | `TestProtocolRouting::*` |
| 4 | 慢回调集成测试未真正触发背压 | **部分修复，覆盖迁移明确** | 真实 4000+ 背压由 Rust 单测直接触发并断言；Python 集成测试改为只断言“慢回调不阻塞下载 + 关键事件完整”并注明覆盖范围 | `src/core/send_message.rs::tests::test_slow_callback_backpressure_keeps_critical_events`、`test/integration/test_security_regressions.py::test_slow_callback_does_not_block_download_and_keeps_critical_events` | 上述两项测试 |
| 5 | 稳定性测试未停止下载器且断言偏弱 | **已修复** | 三个稳定性用例改为等待完成事件、校验最终 MD5、显式 `stop_download` 并断言句柄释放后不可再启动 | `test/stability/test_concurrent_downloaders.py`、`test_repeated_create_destroy.py`、`test_unicode_filename.py` | `test_concurrent_three_downloaders`、`test_repeated_create_destroy`（5 参数化迭代）、`test_unicode_and_special_filenames` |
| 6 | macOS CI 上 `test_socket_reconnects_after_write_failure_and_delivers_critical` 超时 | **已修复（代码与 Linux/Windows 验证；macOS 修复后未实测）** | 根因是测试依赖内核 FIN/RST 时序与固定 sleep，且实现存在 `notify_waiters` 丢唤醒、关闭/连接交叉竞态；改为事件/信号驱动等待 + 确定性故障注入，保留“重连、不丢关键事件、顺序正确”断言 | `src/core/socket_client.rs::tests`、`src/core/websocket_client.rs::tests`、`src/core/send_message.rs::tests` | `test_socket_reconnects_after_write_failure_and_delivers_critical`、`test_socket_queues_before_connect_and_replays_in_order`、`test_blocking_callback_does_not_head_of_line_block_other_callbacks` |
| 7 | 测试服务器缺少可复现 staged/FailIfExists/重试端点 | **已修复** | 新增 `/flaky/<path>` 首次 GET 500 路由及对应测试 | `test/server/test_server.py` | `test_fail_if_exists_pause_resume_and_retry_compatible`、`test_protocol_routing` 相关用例 |

补充：前序安全回归集合 `test/integration/test_security_regressions.py` 已包含 symlink 拒绝、覆盖策略/权限、请求头重定向、HostPolicy、慢回调、零字节文件等 30+ 用例；`test_bugfix_regressions.py` 的 stop/pause 用例已同步为 staged 临时文件语义。

---

## 三、CI 与供应链复审

| # | 问题 | 状态 | 结论与原因 | 位置/证据 |
|---|---|---|---|---|
| 1 | 依赖漏洞（ringbuf RUSTSEC-2026-0293、chrono RUSTSEC-2026-0543） | **已修复** | `librqbit-utp` 固定到含 ringbuf 0.5.2 修复的上游 commit；`librqbit-dht`/`serde_with` 本地 vendor 补丁移除 chrono 依赖；`metalink` 依赖替换为 `quick-xml 0.41` 本地解析 | `Cargo.toml` `[patch.crates-io]`、`vendor/`、`src/core/metalink_downloader.rs` |
| 2 | 缺少依赖审计与 cargo deny 等价检查 | **已修复** | CI 在临时副本生成 `Cargo.lock`（不提交）并执行 `cargo audit --deny warnings` 与 `cargo deny --config deny.toml check advisories bans sources`；`deny.toml` 禁止 chrono、限定 crates.io 与 2 个固定 git 源 | `.github/workflows/build_and_test.yml::security-audit`、`deny.toml`；run `52944439606` 中 `security-audit` success：461 crate dependencies、1712 advisories、`advisories ok, bans ok, sources ok` |
| 3 | GitHub Actions 引用未固定 SHA | **已修复** | workflow 中全部 `uses:` 固定 40 位 commit SHA 并保留版本注释（checkout/cache/upload/download/setup-python/rust-toolchain/upx/gh-release/install-action） | `.github/workflows/build_and_test.yml`、`.github/workflows/apple_build.yml` |
| 4 | 关键直接依赖未精确版本，无 lockfile 漂移风险高 | **已修复（直接依赖层面）** | `Cargo.toml` 直接依赖全部改为 `=x.y.z`；`librqbit-utp`/`librqbit-dualstack-sockets` 固定 git rev；传递依赖仍可能漂移（见残余） | `Cargo.toml` |
| 5 | 同分支新推送取消旧运行、Apple 矩阵串行限制 | **已修复** | `cancel-in-progress` 改为非 tag 取消；移除 Apple matrix `max-parallel: 1` | commit `9641c57`（`.github/workflows/build_and_test.yml`） |
| 6 | Apple 构建占用主流水线且失败/取消策略不清晰 | **已修复（静态与门禁自检验证）** | Apple 构建拆分为独立 `apple_build.yml`（`prepare` 下载主流水线临时 `Cargo.lock`、`build-macos`、`build-ios`、`test-macos`）；主流水线 `apple-gate` 汇总 job 结论：cancelled/skipped 容忍、failure/timed_out 阻断，并在步骤内对 `classify_jobs` 做容忍/阻断规则自检；`release` 依赖 `apple-gate` success | commit `43621dd`（`.github/workflows/apple_build.yml`、`build_and_test.yml::apple-gate`/`release`） |
| 7 | release tag 发布路径与 Apple 失败阻断发布缺少真实验证 | **留有明确边界未修（静态/自检）** | 未推送真实 `v*` tag 触发发布；仅通过 workflow 条件、shell 逻辑与 `apple-gate` 内置自检（`sim_success/sim_cancelled/sim_skipped` 容忍、`sim_failure` 阻断）验证；真实 tag 发布与 Apple failure 阻断场景仍需发布演练确认 | `build_and_test.yml::release`/`apple-gate` 自检步骤 |

---

## 四、验证证据

### 1. 修复提交与 CI run

| 提交 | 内容 | 对应 CI run / 结论 |
|---|---|---|
| `0fcc0e4` | P1/P2 核心修复与测试真实性改造 | run `52910261345`：`供应链安全审计`、Linux/Windows/Android/HarmonyOS 构建、`测试 (ubuntu-latest)`、`测试 (windows-latest)` 全部 success；macOS/iOS 构建因 hosted runner 容量 cancelled，`测试 (macos-latest)` skipped（该 run 整体 failure 仅源于 Apple 取消） |
| `8a70b3c` | 回调重连唤醒竞态修复 + 确定性测试等待 | run `52922027504`：Linux/Windows 构建与测试 success；macOS 构建 cancelled。作为对比，修复前 commit `9641c57` 的 run `52918417730` 中 `测试 (macos-latest)` job 失败（`test_socket_reconnects...` timeout，job `163837268658`） |
| `9641c57` | CI 并发取消策略 + 移除 Apple 矩阵串行限制 | run `52918417730`：Linux/Windows/Android/HarmonyOS 构建、`security-audit`、`测试 (ubuntu-latest)`、`测试 (windows-latest)` 成功；`测试 (macos-latest)` job 失败（上述 socket 超时）；run 整体 API 结论 success（该 job 未阻断整体） |
| `43621dd` | 拆分 Apple workflow + `apple-gate`（cancelled 容忍 / failure 阻断） | 主流水线 run `52944439606`：**success** — `resolve-deps`、`security-audit`、Linux/Windows/Android/HarmonyOS 全部构建、`apple-gate`、`测试 (ubuntu-latest)`、`测试 (windows-latest)` 均 success；`release` skipped（非 tag）。独立 Apple run `52944439711`：**failure**（macOS x86_64/arm64 build success；iOS arm64 device/sim 与 `test-macos` 因 runner 容量 cancelled）；主流水线 `apple-gate` 按设计容忍 cancelled 并 success |

> 说明：`8a70b3c` 修复后多次重跑（`52924710332`、`52932598902`、`52935338147`、`52938500660`、`52941113070` 及 4 个临时 test tag 触发 run）中，GitHub hosted macOS runner 均未在 15 分钟排队窗口内分配（jobs `runnerName=null`、`steps=0`，随后 cancelled），因此 **macOS 测试 job 在 socket 修复后未真正执行过**；这是本报告明确保留的验证缺口。期间为触发重试在 `main` 留下 3 个空提交（`a427a22`、`56ac38f`、`3046eb5`），未强推改写历史；临时 tag 已删除。

### 2. 测试与构建数字

- 本地 `cargo test --workspace`：**126 passed / 0 failed**（`8a70b3c` 后实测；`43621dd` 仅改 workflow，核心代码一致）。
- 本地 `cargo build --release`：在 `0fcc0e4` 实测成功，生成 `target/release/libTaiLerDownloader.so`；`43621dd` 的 CI 上 Linux x86_64/arm64、Windows x86_64/arm64、Android 3 ABI、HarmonyOS 2 ABI release 构建均 success（run `52944439606`）。
- 本地 `python -m pytest test/ -q`（`0fcc0e4` 实测）：**123 passed / 4 skipped**（4 项外部网络用例受沙箱网络限制跳过）。
- CI `测试 (ubuntu-latest)`（run `52944439606`）：Rust **126 passed**，pytest **127 passed / 0 skipped**。
- CI `测试 (windows-latest)`（run `52944439606`）：Rust **123 passed**（3 项 Unix 专属测试不适用），pytest **123 passed / 4 skipped**。
- 依赖审计（本地临时 lockfile）：`cargo audit -D warnings` **0 vulnerabilities / 0 warnings**（461 依赖，1701 条 advisory-db 快照）；CI run `52944439606`：461 crate dependencies、加载 1712 security advisories、`advisories ok, bans ok, sources ok`。

### 3. C ABI 与 JNI 符号核对

- C ABI（`ctypes` 加载 release 库核对）：原有 12 个导出均存在 —— `start_download`、`get_downloader`、`start_download_id`、`start_multiple_downloads_id`、`pause_download`、`resume_download`、`stop_download`、`set_speed_limit`、`set_proxy`、`set_retry_config`、`get_performance_stats`、`free_string`；新增 3 个扩展 —— `set_host_allowlist`、`set_block_private_hosts`、`set_overwrite_policy`（均未改动原有签名）。
- JNI（`src/core/android_export.rs` 源码核对 + `cargo check --features android` 通过）：原 7 个导出名与参数签名保持不变；新增 6 个导出：`Java_com_tthsd_TTHSDLibrary_setSpeedLimit`、`setProxy`、`setRetryConfig`、`setHostAllowlist`、`setBlockPrivateHosts`、`setOverwritePolicy`，合计 13 个 JNI 导出函数（均嵌入 C ABI 同名导出导入）。

---

## 五、残余风险与未消除边界

1. **Torrent Peer/DHT 在默认策略下不受约束**：`.torrent` 元数据与 magnet tracker 已纳入 HostPolicy/代理，但默认（未启用 `block_private`/白名单/代理）策略下 Peer/DHT/UDP 仍可连接任意外部节点；仅在受限策略或代理下以 fail-closed 方式拒绝 Torrent。
2. **JNI 仅做编译校验，未上真机**：新增导出、局部引用释放与异常清理逻辑通过 `cargo check --features android`，未在 Android 真机/JVM 运行验证。
3. **macOS 测试 job 修复后未实测**：`8a70b3c` 后 macOS hosted runner 持续排队 15 分钟自动取消（`runnerName=null`、`steps=0`），`test-macos` 未真正执行；修复后的确定性测试仅由 Linux/Windows CI 与本地 `cargo test` 验证。
4. **HTTP/3 仍依赖系统 DNS 一次解析**：HTTP/3 使用 `HostPolicy::resolve_checked` 解析并固定连接该次校验到的地址，但解析本身仍走系统 DNS 一次查询；DNS 层策略窗口已收敛但未做 DoH/固定解析器级别的完全封闭。
5. **回调 worker 上限 64 后的 overflow 共享**：前 64 个不同回调键各自独立 worker，超过上限的回调键共享 overflow worker，极端大量不同回调键场景仍可能出现有限队头阻塞。
6. **不提交 lockfile 导致传递依赖漂移**：直接依赖已精确固定、关键 git patch 固定 commit，CI 通过临时 `Cargo.lock` 审计；但传递依赖在每次全新解析时仍可能随上游发布漂移，需要持续依赖 CI `security-audit` 拦截新披露漏洞。
7. **release tag 发布路径与「Apple 失败阻断发布」只做了静态与自检验证**：未实际推送 `v*` tag 执行发布，也未真实制造 Apple lane `failure/timed_out` 验证阻断；仅验证了 workflow 条件、`classify_jobs` 内置自检（容忍 cancelled/skipped、阻断 failure）与 `apple-gate` 对本次 Apple cancelled 的实际容忍行为。
8. **其他已知边界**：`block_private` 与 HTTP 代理组合被直接拒绝（功能不可同时使用）；HTTP 分片失败/暂停后 staging 临时文件保留到续传完成或 `stop_download` 才清理；SFTP 固定解析连接缺少真实 SFTP 服务器集成测试；Torrent `total==0` 完成判定无真实 BT 集成用例；BitTorrent 输出目录/文件权限由 `librqbit` 自行管理。

---

## 六、总括判断

在已覆盖并实际执行验证的范围内（Linux/Windows CI、本地 `cargo test`/`cargo build --release`/pytest、依赖审计与 Linux/Windows 构建测试），当前 `main` 满足「稳定、无已知高危安全漏洞」；该结论不构成绝对保证——macOS 测试在 socket 修复后尚未实测，Torrent 默认策略 Peer/DHT、JNI 真机运行时、HTTP/3 系统 DNS、Apple 发布门禁真实演练等边界仍如第五节所列。
