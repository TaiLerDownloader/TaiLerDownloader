"""针对 2026-12-27 体检报告 17 项产品问题的回归测试。

每个测试用例在文档字符串中标注对应问题编号。
"""

from __future__ import annotations

import threading
import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


def _wait_for(predicate, timeout: float = 10.0, interval: float = 0.05) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(interval)
    return bool(predicate())


def _wait_for_md5(path: Path, expected_md5: str, timeout: float = 15.0) -> bool:
    return _wait_for(
        lambda: path.exists() and path.stat().st_size > 0 and md5_file(path) == expected_md5,
        timeout=timeout,
    )


@pytest.mark.integration
class TestP0CrashAndDeadlock:
    def test_01_callback_can_call_stop_download(self, tld_instance, base_url, tmp_download_dir):
        """问题 1：回调中调用同步导出 API（stop_download）不得 abort 进程。"""
        url = f"{base_url}/medium_1mb.bin"
        save_path = str(tmp_download_dir / "callback_stop.bin")
        events: list[str] = []
        after_stop: list[str] = []
        holder: dict = {}
        stop_results: list[bool] = []
        stopped = threading.Event()

        dl = tld_instance._dl

        def callback(event, msg):
            etype = event.get("Type", "")
            events.append(etype)
            if holder.get("stopped"):
                after_stop.append(etype)
                return
            if etype == "startOne" and not holder.get("called"):
                holder["called"] = True
                stop_results.append(dl.stop_download(holder["dl_id"]))
                holder["stopped"] = True
                stopped.set()

        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[save_path],
            thread_count=4,
            callback=callback,
        )
        assert dl_id > 0
        holder["dl_id"] = dl_id
        dl.set_speed_limit(dl_id, 64 * 1024)
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)

        assert stopped.wait(10), f"回调未触发 stop_download: {events}"
        time.sleep(0.5)
        assert stop_results == [True], f"回调内 stop_download 应返回 True: {stop_results}"
        assert after_stop == [], f"stop 返回后不应再收到事件: {after_stop}"

    def test_02_remote_callback_url_init_no_crash(self, tld_instance, base_url, tmp_download_dir, manifest):
        """问题 2：启用 WebSocket/Socket 远程回调时初始化不得崩溃。"""
        dl = tld_instance._dl
        expected = str(manifest["tiny_1kb.bin"]["md5"])

        # WebSocket 路径（连接失败应静默降级）
        ws_path = tmp_download_dir / "ws_cb.bin"
        ws_id = dl.start_download(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(ws_path)],
            thread_count=2,
            use_callback_url=True,
            remote_callback_url="ws://127.0.0.1:1/ws",
            use_socket=False,
        )
        assert ws_id > 0
        assert _wait_for_md5(ws_path, expected, 10), "WebSocket 回调不可达时下载仍应成功"
        assert dl.stop_download(ws_id)

        # Socket 路径（传入 URL 形式地址，不得 AddrParseError panic）
        sock_path = tmp_download_dir / "sock_cb.bin"
        sock_id = dl.start_download(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(sock_path)],
            thread_count=2,
            use_callback_url=True,
            remote_callback_url="http://127.0.0.1:1/cb",
            use_socket=True,
        )
        assert sock_id > 0
        assert _wait_for_md5(sock_path, expected, 10), "Socket 回调不可达时下载仍应成功"
        assert dl.stop_download(sock_id)

    def test_03_setters_do_not_block_during_download(self, tld_instance, base_url, tmp_download_dir):
        """问题 3：下载中调用 setter 不阻塞，且不与 stop_download 死锁。"""
        url = f"{base_url}/medium_1mb.bin"
        save_path = str(tmp_download_dir / "setters.bin")
        dl = tld_instance._dl
        dl_id = dl.get_downloader(urls=[url], save_paths=[save_path], thread_count=4)
        assert dl_id > 0
        dl.set_speed_limit(dl_id, 128 * 1024)
        assert dl.start_download_by_id(dl_id)
        time.sleep(0.3)

        results: dict[str, tuple[bool, float]] = {}

        def run_setter(name, fn):
            start = time.time()
            results[name] = (fn(), time.time() - start)

        threads = [
            threading.Thread(target=run_setter, args=("speed", lambda: dl.set_speed_limit(dl_id, 256 * 1024))),
            threading.Thread(target=run_setter, args=("proxy", lambda: dl.set_proxy(dl_id, None))),
            threading.Thread(target=run_setter, args=("retry", lambda: dl.set_retry_config(dl_id, 2, 100, 500))),
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=2.0)
            assert not t.is_alive(), "下载过程中 setter 调用阻塞超过 2s"

        for name, (ok, elapsed) in results.items():
            assert ok, f"{name} setter 返回失败"
            assert elapsed < 1.0, f"{name} setter 耗时 {elapsed:.2f}s"

        stop_result: list[bool] = []

        def do_stop():
            stop_result.append(dl.stop_download(dl_id))

        stop_thread = threading.Thread(target=do_stop)
        stop_thread.start()
        stop_thread.join(timeout=2.0)
        assert not stop_thread.is_alive(), "stop_download 被 setter 死锁阻塞"
        assert stop_result == [True]


@pytest.mark.integration
class TestP1CoreBehavior:
    def test_04_stop_cancels_http_download(self, tld_instance, base_url, tmp_download_dir, test_server):
        """问题 4/16：stop 立即中止 HTTP 连接、停止写入，且 stop 后不再投递事件。"""
        url = f"{base_url}/medium_1mb.bin"
        save_path = Path(tmp_download_dir / "stop_cancel.bin")
        events: list[str] = []
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[str(save_path)],
            thread_count=4,
            callback=lambda e, m: events.append(e.get("Type", "")),
        )
        assert dl_id > 0
        dl.set_speed_limit(dl_id, 128 * 1024)
        assert dl.start_download_by_id(dl_id)

        def staging_files():
            return [p for p in tmp_download_dir.iterdir() if p.name.endswith(".tldpart")]

        # P1-2 起分片写入随机 staging 临时文件，最终目标在原子提交前不出现
        assert _wait_for(lambda: bool(staging_files()) and max(p.stat().st_size for p in staging_files()) > 0, 5)

        start = time.time()
        assert dl.stop_download(dl_id), "停止失败"
        elapsed = time.time() - start
        assert elapsed < 2.0, f"stop_download 耗时过长: {elapsed:.2f}s"

        events_at_stop = len(events)
        requests_at_stop = len(test_server.request_log)
        assert not save_path.exists(), "未提交的下载不应产生最终文件"
        time.sleep(1.0)
        assert not staging_files(), "stop 后应清理 staging 临时文件"
        assert not save_path.exists(), "stop 后不应提交最终文件"
        assert len(events) == events_at_stop, f"stop 后仍收到事件: {events[events_at_stop:]}"
        assert len(test_server.request_log) == requests_at_stop, "stop 后仍在发起新请求"

    def test_05_pause_resume_async_and_continue(self, tld_instance, base_url, tmp_download_dir, manifest, test_server):
        """问题 5/17：pause 立即停传；resume 异步返回；按 Range 续传且不重复启动。"""
        url = f"{base_url}/large_10mb.bin"
        save_path = Path(tmp_download_dir / "pause_resume.bin")
        events: list[str] = []
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[str(save_path)],
            thread_count=8,
            chunk_size_mb=1,
            callback=lambda e, m: events.append(e.get("Type", "")),
        )
        assert dl_id > 0
        dl.set_speed_limit(dl_id, 2 * 1024 * 1024)
        assert dl.start_download_by_id(dl_id)

        def staging_files():
            return [p for p in tmp_download_dir.iterdir() if p.name.endswith(".tldpart")]

        assert _wait_for(
            lambda: bool(staging_files()) and max(p.stat().st_size for p in staging_files()) >= 65536,
            5,
        )

        start = time.time()
        assert dl.pause_download(dl_id), "暂停失败"
        assert time.time() - start < 2.0, "pause 应快速返回"
        size_at_pause = max(p.stat().st_size for p in staging_files())
        assert not save_path.exists(), "暂停时最终目标不应出现（未原子提交）"
        assert size_at_pause < 10 * 1024 * 1024, "暂停时不应预分配/完成整个文件（问题 17）"
        time.sleep(0.5)
        assert max(p.stat().st_size for p in staging_files()) == size_at_pause, "pause 后 staging 文件仍在增长"

        requests_before_resume = len(test_server.request_log)
        start = time.time()
        assert dl.resume_download(dl_id), "恢复失败"
        assert time.time() - start < 1.0, "resume_download 应异步立即返回"

        expected = str(manifest["large_10mb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 20), "恢复后未完成或文件损坏"
        assert md5_file(save_path) == expected
        assert not staging_files(), "提交完成后应移除 staging 临时文件"
        assert _wait_for(lambda: "end" in events, 5), f"应收到 end 事件: {events}"
        time.sleep(0.1)

        event_types = events
        assert event_types.count("start") == 1, f"resume 不应重复 start: {event_types}"
        assert event_types.count("startOne") == 1, f"resume 不应重复 startOne: {event_types}"
        assert event_types[-1] == "end", f"最后事件应为 end: {event_types}"
        assert "err" not in event_types

        # 恢复后的请求应使用 Range 且从非 0 偏移继续
        resume_ranges = [
            r["headers"].get("range", "")
            for r in test_server.request_log[requests_before_resume:]
            if r["path"].split("?")[0] == "/large_10mb.bin"
        ]
        starts = []
        for rng in resume_ranges:
            if rng.startswith("bytes="):
                try:
                    starts.append(int(rng[len("bytes="):].split("-")[0]))
                except ValueError:
                    pass
        assert any(s > 0 for s in starts), f"恢复后未从已完成偏移续传: {resume_ranges}"
        assert dl.stop_download(dl_id)

    def test_06_07_user_agent_and_headers_for_head_and_get(self, tld_instance, base_url, tmp_download_dir, manifest, test_server):
        """问题 6/7：自定义 UA 与 headers 同时应用于 HEAD 和 GET。"""
        url = f"{base_url}/auth/tiny_1kb.bin"
        save_path = Path(tmp_download_dir / "ua_headers.bin")
        log_start = len(test_server.request_log)
        dl = tld_instance._dl
        dl_id = dl.start_download(
            urls=[url],
            save_paths=[str(save_path)],
            thread_count=2,
            user_agent="MyCustomUA/1.0",
            headers={"X-Token": "secret"},
        )
        assert dl_id > 0
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 10), "携带鉴权 header 的下载应成功"

        requests = [r for r in test_server.request_log[log_start:] if r["path"].startswith("/auth/")]
        methods = {r["method"] for r in requests}
        assert "HEAD" in methods and "GET" in methods
        for r in requests:
            assert r["headers"].get("user-agent") == "MyCustomUA/1.0", f"{r['method']} UA 不正确"
            assert r["headers"].get("x-token") == "secret", f"{r['method']} 缺少鉴权 header"
        dl.stop_download(dl_id)

    def test_10_zero_negative_thread_and_chunk(self, tld_instance, base_url, tmp_download_dir, manifest):
        """问题 10：thread_count/chunk_size_mb 为 0 或负数时归一化，不 panic 且无 err。"""
        dl = tld_instance._dl
        expected = str(manifest["small_100kb.bin"]["md5"])
        for thread_count, chunk_size_mb in [(0, 0), (-2, -5), (0, 1), (2, 0)]:
            save_path = Path(tmp_download_dir / f"invalid_params_{thread_count}_{chunk_size_mb}.bin")
            errors: list[str] = []

            def callback(event, msg):
                if event.get("Type") == "err":
                    errors.append(msg.get("Error", ""))

            dl_id = dl.get_downloader(
                urls=[f"{base_url}/small_100kb.bin"],
                save_paths=[str(save_path)],
                thread_count=thread_count,
                chunk_size_mb=chunk_size_mb,
                callback=callback,
            )
            assert dl_id > 0
            dl.set_retry_config(dl_id, max_retries=0)
            assert dl.start_download_by_id(dl_id)
            assert _wait_for_md5(save_path, expected, 10), f"参数 ({thread_count}, {chunk_size_mb}) 下载失败"
            assert not errors, f"参数 ({thread_count}, {chunk_size_mb}) 产生错误: {errors}"
            dl.stop_download(dl_id)

    def test_11_http3_endpoint_and_fallback_to_http(self, tld_instance, base_url, tmp_download_dir, manifest):
        """明文 http + Alt-Svc 头不会进入 HTTP/3/QUIC（H3 仅对 https 探测），应直接由 HTTP 下载成功。

        真实 QUIC 探测/回退由 Rust 单元测试 test_build_quic_endpoint_succeeds_in_runtime 与
        Python 网络用例 TestHTTP3Probe（https://）覆盖；此处断言实际路由行为：不因 Alt-Svc 头
        误入 QUIC 导致 4s 握手超时或错误事件。
        """
        url = f"{base_url}/h3fake/tiny_1kb.bin"
        save_path = Path(tmp_download_dir / "h3_fallback.bin")
        errors: list[str] = []

        def callback(event, msg):
            if event.get("Type") == "err":
                errors.append(str(msg.get("Error", "")))

        dl = tld_instance._dl
        started = time.time()
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 10), "明文 HTTP（带 Alt-Svc 头）应直接下载成功"
        elapsed = time.time() - started
        assert elapsed < 3.0, f"明文 HTTP 不应尝试 QUIC 握手（耗时 {elapsed:.2f}s）"
        assert not errors, f"不应产生错误事件: {errors}"
        assert md5_file(save_path) == expected
        dl.stop_download(dl_id)

    def test_12_range_ignored_fallback(self, tld_instance, base_url, tmp_download_dir, manifest):
        """问题 12：服务器忽略 Range 时回退单连接全量下载，不产生损坏文件。"""
        url = f"{base_url}/no-range/small_100kb.bin"
        save_path = Path(tmp_download_dir / "no_range.bin")
        errors: list[str] = []

        def callback(event, msg):
            if event.get("Type") == "err":
                errors.append(msg.get("Error", ""))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[str(save_path)],
            thread_count=4,
            chunk_size_mb=1,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["small_100kb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 10), "忽略 Range 的服务器应回退单连接下载且 MD5 正确"
        assert not errors, f"回退下载不应产生错误事件: {errors}"
        dl.stop_download(dl_id)

    def test_14_metalink_validation_and_fallback(self, tld_instance, base_url, tmp_download_dir, manifest):
        """问题 14：Metalink 校验状态码/大小/哈希，失败切换镜像或报错。"""
        dl = tld_instance._dl

        # 404 镜像：必须失败并产生 err，不能把错误页当成功
        bad_path = Path(tmp_download_dir / "bad_meta4.bin")
        bad_errors: list[str] = []
        bad_id = dl.get_downloader(
            urls=[f"{base_url}/bad_meta4.meta4"],
            save_paths=[str(bad_path)],
            thread_count=2,
            callback=lambda e, m: bad_errors.append(m.get("Error", "")) if e.get("Type") == "err" else None,
        )
        assert bad_id > 0
        dl.set_retry_config(bad_id, max_retries=0)
        assert dl.start_download_by_id(bad_id)
        assert _wait_for(lambda: bool(bad_errors), 10), "404 镜像应产生 err 事件"
        assert not (bad_path.exists() and bad_path.stat().st_size == len(b"<html>not found</html>"))
        dl.stop_download(bad_id)

        # 多镜像：第一个 404，第二个有效且带 sha-256，应成功
        multi_path = Path(tmp_download_dir / "multi_meta4.bin")
        multi_id = dl.start_download(
            urls=[f"{base_url}/multi_meta4.meta4"],
            save_paths=[str(multi_path)],
            thread_count=2,
        )
        assert multi_id > 0
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for_md5(multi_path, expected, 10), "Metalink 应切换到可用镜像并校验通过"
        dl.stop_download(multi_id)

        # 哈希不匹配：必须报错并清理文件
        hash_path = Path(tmp_download_dir / "badhash_meta4.bin")
        hash_errors: list[str] = []
        hash_id = dl.get_downloader(
            urls=[f"{base_url}/badhash_meta4.meta4"],
            save_paths=[str(hash_path)],
            thread_count=2,
            callback=lambda e, m: hash_errors.append(m.get("Error", "")) if e.get("Type") == "err" else None,
        )
        assert hash_id > 0
        dl.set_retry_config(hash_id, max_retries=0)
        assert dl.start_download_by_id(hash_id)
        assert _wait_for(lambda: bool(hash_errors), 10), "哈希不匹配应产生 err 事件"
        assert not hash_path.exists(), "哈希校验失败后不应保留损坏文件"
        dl.stop_download(hash_id)

        # Metalink 文件本身 404
        meta404_errors: list[str] = []
        meta404_id = dl.get_downloader(
            urls=[f"{base_url}/meta4_404.meta4"],
            save_paths=[str(tmp_download_dir / "meta404.bin")],
            thread_count=2,
            callback=lambda e, m: meta404_errors.append(m.get("Error", "")) if e.get("Type") == "err" else None,
        )
        assert meta404_id > 0
        dl.set_retry_config(meta404_id, max_retries=0)
        assert dl.start_download_by_id(meta404_id)
        assert _wait_for(lambda: bool(meta404_errors), 10), "Metalink 自身 404 应产生 err 事件"
        dl.stop_download(meta404_id)

    def test_15_performance_stats_isolated_per_downloader(self, tld_instance, base_url, tmp_download_dir, manifest):
        """问题 15：性能统计与进度事件按下载器独立，不跨下载器累计。"""
        dl = tld_instance._dl
        size = 1024 * 1024
        expected = str(manifest["medium_1mb.bin"]["md5"])

        # 下载器 A 完成 1MB
        path_a = Path(tmp_download_dir / "stats_a.bin")
        events_a: list[str] = []
        id_a = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(path_a)],
            thread_count=4,
            callback=lambda e, m: events_a.append(e.get("Type", "")),
        )
        assert id_a > 0
        assert dl.start_download_by_id(id_a)
        assert _wait_for_md5(path_a, expected, 10)
        assert _wait_for(lambda: "end" in events_a, 5)
        stats_a = dl.get_performance_stats(id_a)
        assert stats_a.get("total_bytes", 0) >= size, f"下载器 A 统计异常: {stats_a}"
        dl.stop_download(id_a)

        # 下载器 B：首个 update 的 Downloaded 应从 0 附近开始，且统计不超过自身文件大小
        path_b = Path(tmp_download_dir / "stats_b.bin")
        updates_b: list[dict] = []
        end_b = threading.Event()

        def cb_b(event, msg):
            if event.get("Type") == "update":
                updates_b.append(msg)
            elif event.get("Type") in ("end", "endOne"):
                end_b.set()

        id_b = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(path_b)],
            thread_count=4,
            callback=cb_b,
        )
        assert id_b > 0
        dl.set_speed_limit(id_b, 512 * 1024)
        assert dl.start_download_by_id(id_b)
        assert _wait_for_md5(path_b, expected, 12)
        assert end_b.wait(5)
        stats_b = dl.get_performance_stats(id_b)
        assert 0 <= stats_b.get("total_bytes", 0) <= size, f"下载器 B 统计混入其他下载器数据: {stats_b}"
        assert updates_b, "下载器 B 应收到 update 事件"
        downloaded_values = [u.get("Downloaded", 0) for u in updates_b]
        assert all(0 <= v <= size for v in downloaded_values), f"Downloaded 超出自身文件大小: {downloaded_values}"
        assert min(downloaded_values) < size // 2, f"首个进度应从 0 附近开始，实际: {downloaded_values[:5]}"
        dl.stop_download(id_b)

    def test_16_event_order_and_no_events_after_stop(self, tld_instance, base_url, tmp_download_dir, manifest):
        """问题 16：事件按 start → startOne → endOne → end 顺序投递；err 不晚于 end。"""
        dl = tld_instance._dl

        # 正常下载顺序
        events: list[str] = []
        save_path = Path(tmp_download_dir / "order_ok.bin")
        id_ok = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=lambda e, m: events.append(e.get("Type", "")),
        )
        assert id_ok > 0
        assert dl.start_download_by_id(id_ok)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 10)
        assert _wait_for(lambda: "end" in events, 5)
        time.sleep(0.1)
        assert events.index("start") < events.index("startOne")
        assert events.index("startOne") < events.index("endOne")
        assert events.index("endOne") < events.index("end")
        assert events[-1] == "end", f"end 应是最后一个事件: {events}"
        assert "err" not in events
        dl.stop_download(id_ok)

        # 失败下载：err 必须在 end 之前
        err_events: list[str] = []
        id_err = dl.get_downloader(
            urls=[f"{base_url}/nonexistent_file.bin"],
            save_paths=[str(tmp_download_dir / "order_err.bin")],
            thread_count=2,
            callback=lambda e, m: err_events.append(e.get("Type", "")),
        )
        assert id_err > 0
        dl.set_retry_config(id_err, max_retries=0)
        assert dl.start_download_by_id(id_err)
        assert _wait_for(lambda: "end" in err_events, 10)
        time.sleep(0.1)
        assert "err" in err_events
        assert err_events.index("err") < err_events.index("endOne") < err_events.index("end"), err_events
        assert err_events[-1] == "end", f"end 应是最后一个事件: {err_events}"
        dl.stop_download(id_err)


@pytest.mark.integration
class TestSlowRegressions:
    @pytest.mark.slow
    def test_13_stall_timeout_detected(self, tld_instance, base_url, tmp_download_dir):
        """问题 13：连接停滞超过 30s 应报 connection stalled 并按重试策略处理。"""
        errors: list[str] = []
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/stall"],
            save_paths=[str(tmp_download_dir / "stall.bin")],
            thread_count=2,
            callback=lambda e, m: errors.append(m.get("Error", "")) if e.get("Type") == "err" else None,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)

        assert _wait_for(lambda: bool(errors), 40, interval=0.2), "30s 无数据应触发 stall 超时错误"
        assert any("stall" in err.lower() for err in errors), f"错误信息应包含 stalled: {errors}"
        dl.stop_download(dl_id)
