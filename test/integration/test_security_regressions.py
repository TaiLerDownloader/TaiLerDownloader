"""安全与缺陷加固回归测试（2026-12-28）。

覆盖：URL/代理/回调地址 scheme 校验、超限文件大小拒绝、响应体越界、
Metalink 描述文件限流、挂起响应取消、FTPS 明文降级拒绝、
ED2K 危险 hash 拒绝、Range 自定义 header 覆盖修复。
"""

from __future__ import annotations

import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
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


def _collect_errors() -> tuple[list[str], object]:
    errors: list[str] = []

    def callback(event, msg):
        if event.get("Type") == "err":
            errors.append(str(msg.get("Error", "")))

    return errors, callback


@pytest.mark.integration
class TestUrlAndProxyValidation:
    def test_http_rejects_dangerous_schemes_without_writing_file(self, tld_instance, tmp_download_dir):
        dl = tld_instance._dl
        for idx, url in enumerate(["file:///etc/passwd", "gopher://127.0.0.1:1/x"]):
            errors, callback = _collect_errors()
            save_path = tmp_download_dir / f"scheme_{idx}.bin"
            dl_id = dl.get_downloader(
                urls=[url],
                save_paths=[str(save_path)],
                thread_count=2,
                callback=callback,
            )
            assert dl_id > 0
            dl.set_retry_config(dl_id, max_retries=0)
            assert dl.start_download_by_id(dl_id)
            assert _wait_for(lambda: bool(errors), 10), f"{url} 应产生错误事件"
            assert any("scheme" in e.lower() or "invalid url" in e.lower() for e in errors), errors
            assert not save_path.exists(), f"{url} 不应创建目标文件"
            dl.stop_download(dl_id)

    def test_set_proxy_rejects_dangerous_urls(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "proxy_reject.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0

        for bad_proxy in [
            "file:///etc/passwd",
            "ftp://127.0.0.1:21",
            "not a url",
            "http://127.0.0.1:0",
            "http://127.0.0.1:8080\r\nX-Injected: 1",
        ]:
            assert not dl.set_proxy(dl_id, bad_proxy), f"危险代理应被拒绝: {bad_proxy!r}"

        assert dl.start_download_by_id(dl_id)
        assert _wait_for(
            lambda: save_path.exists() and md5_file(save_path) == str(manifest["tiny_1kb.bin"]["md5"]),
            10,
        ), "被拒绝的代理配置不应生效，直连下载应成功"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestSizeAndBodyLimits:
    def test_huge_declared_file_size_rejected_before_creating_file(self, tld_instance, base_url, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "huge_declared.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/huge/file.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10), "超出上限的远端文件大小应报错"
        assert not save_path.exists(), "超限文件不应被创建"
        dl.stop_download(dl_id)

    def test_single_stream_response_exceeding_declared_size_is_capped(self, tld_instance, base_url, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "oversize.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/oversize/file.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10), "响应体超过声明大小时应报错"
        size = save_path.stat().st_size if save_path.exists() else 0
        assert size <= 1024, f"不应把超出声明大小的数据写入文件，实际 {size}"
        dl.stop_download(dl_id)

    def test_oversized_metalink_document_rejected(self, tld_instance, base_url, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "huge_meta4.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/huge_meta4.meta4"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 15), "超大 Metalink 描述文件应被拒绝"
        assert any("too large" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestProtocolHardening:
    def test_stop_cancels_hanging_response_headers_quickly(self, tld_instance, base_url, tmp_download_dir, test_server):
        dl = tld_instance._dl
        log_start = len(test_server.request_log)
        save_path = tmp_download_dir / "slowheaders.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/slowheaders"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)

        assert _wait_for(
            lambda: any(r["path"] == "/slowheaders" for r in test_server.request_log[log_start:]),
            5,
        ), "应已向远端发起请求"
        time.sleep(0.2)
        start = time.time()
        assert dl.stop_download(dl_id)
        elapsed = time.time() - start
        assert elapsed < 1.5, f"stop 应及时取消挂起请求，实际耗时 {elapsed:.2f}s"
        assert not save_path.exists()

    def test_ftps_scheme_rejected_to_avoid_plaintext_downgrade(self, tld_instance, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "ftps.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=["ftps://127.0.0.1:1/file.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("ftps" in e.lower() or "plaintext" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)

    def test_ed2k_rejects_hash_with_path_characters(self, tld_instance, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "ed2k.bin"
        bad_hash = "../" * 10 + "AB"  # 32 字符但包含路径分隔符
        assert len(bad_hash) == 32
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"ed2k://|file|test.iso|1024|{bad_hash}|/"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("ed2k" in e.lower() or "hash" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestCallbackUrlHardening:
    def test_invalid_remote_callback_urls_do_not_break_download(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        expected = str(manifest["tiny_1kb.bin"]["md5"])

        for idx, (use_socket, cb_url) in enumerate([
            (False, "file:///etc/passwd"),
            (False, "gopher://127.0.0.1:1/x"),
            (True, "file:///etc/passwd"),
            (True, "gopher://127.0.0.1:1/x"),
        ]):
            save_path = tmp_download_dir / f"cb_invalid_{idx}.bin"
            dl_id = dl.start_download(
                urls=[f"{base_url}/tiny_1kb.bin"],
                save_paths=[str(save_path)],
                thread_count=2,
                use_callback_url=True,
                remote_callback_url=cb_url,
                use_socket=use_socket,
            )
            assert dl_id > 0
            assert _wait_for(
                lambda: save_path.exists() and md5_file(save_path) == expected,
                10,
            ), f"无效回调地址 {cb_url} 不应影响下载"
            dl.stop_download(dl_id)

    def test_remote_callback_respects_host_policy(
        self, tld_instance, base_url, tmp_download_dir, manifest
    ):
        """远程回调链路（WebSocket/Socket）必须遵循主机白名单，不能成为 SSRF 通道。

        说明：下载测试服务器本身位于 127.0.0.1，因此集成测试用白名单放行下载主机、
        拒绝回调主机（localhost）验证策略生效；block_private 对 ws/socket 回调的
        拦截由 Rust 单元测试 test_websocket_callback_applies_host_policy /
        test_socket_callback_applies_host_policy 覆盖。
        """
        import socket

        dl = tld_instance._dl
        expected = str(manifest["tiny_1kb.bin"]["md5"])

        for idx, use_socket in enumerate([False, True]):
            listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            listener.bind(("127.0.0.1", 0))
            listener.listen(4)
            listener.settimeout(0.2)
            port = listener.getsockname()[1]
            accepted: list[int] = []
            stop = threading.Event()

            def accept_loop():
                while not stop.is_set():
                    try:
                        conn, _ = listener.accept()
                        accepted.append(1)
                        conn.close()
                    except socket.timeout:
                        continue
                    except OSError:
                        break

            thread = threading.Thread(target=accept_loop, daemon=True)
            thread.start()
            try:
                save_path = tmp_download_dir / f"cb_policy_{idx}.bin"
                cb_url = f"ws://localhost:{port}" if not use_socket else f"localhost:{port}"
                dl_id = dl.get_downloader(
                    urls=[f"{base_url}/tiny_1kb.bin"],
                    save_paths=[str(save_path)],
                    thread_count=2,
                    use_callback_url=True,
                    remote_callback_url=cb_url,
                    use_socket=use_socket,
                )
                assert dl_id > 0
                assert dl.set_host_allowlist(dl_id, ["127.0.0.1"])
                assert dl.start_download_by_id(dl_id)
                assert _wait_for(
                    lambda: save_path.exists() and md5_file(save_path) == expected,
                    10,
                ), "回调主机被白名单拒绝不应影响下载本身"
                time.sleep(0.5)
                assert not accepted, (
                    f"回调主机不在白名单时不应建立连接 (use_socket={use_socket})"
                )
                dl.stop_download(dl_id)
            finally:
                stop.set()
                listener.close()
                thread.join(timeout=2)


@pytest.mark.integration
class TestHeaderHardening:
    def test_custom_range_header_cannot_corrupt_chunked_download(
        self, tld_instance, base_url, tmp_download_dir, manifest
    ):
        save_path = tmp_download_dir / "range_override.bin"
        dl = tld_instance._dl
        dl_id = dl.start_download(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(save_path)],
            thread_count=4,
            chunk_size_mb=1,
            headers={"Range": "bytes=0-1"},
            task_headers=[{"Range": "bytes=0-0"}],
        )
        assert dl_id > 0
        expected = str(manifest["medium_1mb.bin"]["md5"])
        assert _wait_for(
            lambda: save_path.exists() and md5_file(save_path) == expected,
            15,
        ), "自定义 Range header 不应覆盖分片 Range 导致文件损坏"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestRedirectHardening:
    def test_same_origin_redirect_keeps_custom_headers(self, tld_instance, base_url, tmp_download_dir, manifest, test_server):
        log_start = len(test_server.request_log)
        save_path = tmp_download_dir / "redirect_same.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/redirect-same"],
            save_paths=[str(save_path)],
            thread_count=2,
            headers={"X-Token": "secret"},
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == expected, 10)
        target_requests = [
            r for r in test_server.request_log[log_start:]
            if r["path"] == "/auth/tiny_1kb.bin"
        ]
        assert target_requests, "同源重定向应跟随到 /auth/tiny_1kb.bin"
        for r in target_requests:
            assert r["headers"].get("x-token") == "secret", "同源重定向应保留自定义 header"
        dl.stop_download(dl_id)

    def test_cross_origin_redirect_strips_custom_headers(self, tld_instance, base_url, tmp_download_dir):
        received: list[dict] = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                pass

            def _record(self):
                received.append({
                    "method": self.command,
                    "headers": {k.lower(): v for k, v in self.headers.items()},
                })

            def do_HEAD(self):
                self._record()
                self.send_response(200)
                self.send_header("Content-Length", "1024")
                self.end_headers()

            def do_GET(self):
                self._record()
                self.send_response(200)
                self.send_header("Content-Length", "1024")
                self.end_headers()
                try:
                    self.wfile.write(b"A" * 1024)
                except (BrokenPipeError, ConnectionResetError):
                    pass

        secondary = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        secondary_port = secondary.server_address[1]
        thread = threading.Thread(target=secondary.serve_forever, daemon=True)
        thread.start()
        try:
            save_path = tmp_download_dir / "redirect_cross.bin"
            dl = tld_instance._dl
            dl_id = dl.get_downloader(
                urls=[f"{base_url}/redirect-cross?port={secondary_port}"],
                save_paths=[str(save_path)],
                thread_count=2,
                headers={"X-Token": "secret", "X-Custom": "sensitive"},
            )
            assert dl_id > 0
            assert dl.start_download_by_id(dl_id)
            assert _wait_for(lambda: save_path.exists() and save_path.stat().st_size == 1024, 10), (
                "跨域重定向目标应能正常下载"
            )
            assert received, "跨域目标应收到请求"
            for req in received:
                assert "x-token" not in req["headers"], f"跨域重定向泄露 X-Token: {req}"
                assert "x-custom" not in req["headers"], f"跨域重定向泄露自定义 header: {req}"
                assert "user-agent" in req["headers"], "安全默认头应保留"
            dl.stop_download(dl_id)
        finally:
            secondary.shutdown()
            secondary.server_close()
            thread.join(timeout=2)

    def test_redirect_to_file_scheme_rejected(self, tld_instance, base_url, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "redirect_file.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/redirect-file"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("scheme" in e.lower() or "redirect" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestHostPolicyHardening:
    def test_allowlist_allows_and_blocks(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "allowlist_ok.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        assert not dl.set_host_allowlist(dl_id, ["http://bad/host"]), "非法白名单应被拒绝"
        assert dl.set_host_allowlist(dl_id, ["127.0.0.1", "*.example.com"])
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == expected, 10)
        dl.stop_download(dl_id)

        blocked_path = tmp_download_dir / "allowlist_blocked.bin"
        errors, callback = _collect_errors()
        dl_id2 = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(blocked_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id2 > 0
        assert dl.set_host_allowlist(dl_id2, ["example.com"])
        dl.set_retry_config(dl_id2, max_retries=0)
        assert dl.start_download_by_id(dl_id2)
        assert _wait_for(lambda: bool(errors), 10), "不在白名单的主机应被拒绝"
        assert any("allowlist" in e.lower() for e in errors), errors
        assert not blocked_path.exists()
        dl.stop_download(dl_id2)

    def test_block_private_hosts_rejects_loopback(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "block_private.bin"
        errors, callback = _collect_errors()
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        assert dl.set_block_private_hosts(dl_id, True)
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10), "禁止私网时应拒绝 127.0.0.1"
        assert any("private" in e.lower() or "local" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)

        # 关闭封禁后可正常下载
        save_path2 = tmp_download_dir / "block_private_off.bin"
        dl_id2 = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path2)],
            thread_count=2,
        )
        assert dl_id2 > 0
        assert dl.set_block_private_hosts(dl_id2, False)
        assert dl.set_host_allowlist(dl_id2, None)
        assert dl.start_download_by_id(dl_id2)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for(lambda: save_path2.exists() and md5_file(save_path2) == expected, 10)
        dl.stop_download(dl_id2)


@pytest.mark.integration
class TestFileWriteHardening:
    def test_symlink_target_is_rejected(self, tld_instance, base_url, tmp_download_dir):
        import os
        import stat

        if os.name != "posix":
            pytest.skip("符号链接测试仅适用于 POSIX")

        victim = tmp_download_dir / "victim.txt"
        victim.write_bytes(b"original-secret")
        link = tmp_download_dir / "symlink_target.bin"
        link.symlink_to(victim)

        errors, callback = _collect_errors()
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(link)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10), "符号链接目标应被拒绝"
        assert any("symlink" in e.lower() for e in errors), errors
        assert victim.read_bytes() == b"original-secret", "不得跟随符号链接覆盖目标"
        assert stat.S_ISLNK(link.lstat().st_mode), "符号链接本身不应被替换"
        dl.stop_download(dl_id)

    def test_overwrite_policy_and_permissions(self, tld_instance, base_url, tmp_download_dir, manifest):
        import os
        import stat

        dl = tld_instance._dl
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        save_path = tmp_download_dir / "existing.bin"
        save_path.write_bytes(b"old-content")

        # FailIfExists：目标已存在时拒绝下载，不覆盖原内容
        errors, callback = _collect_errors()
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        assert not dl.set_overwrite_policy(dl_id, "invalid-policy")
        assert dl.set_overwrite_policy(dl_id, "fail_if_exists")
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10), "FailIfExists 策略应报错"
        assert save_path.read_bytes() == b"old-content", "FailIfExists 不得覆盖已有文件"
        dl.stop_download(dl_id)

        # Overwrite：原子替换旧文件，新文件权限 0600（POSIX）
        dl_id2 = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id2 > 0
        assert dl.set_overwrite_policy(dl_id2, "overwrite")
        assert dl.start_download_by_id(dl_id2)
        assert _wait_for(
            lambda: save_path.exists() and md5_file(save_path) == expected,
            10,
        ), "Overwrite 策略应替换目标文件"
        if os.name == "posix":
            mode = stat.S_IMODE(save_path.stat().st_mode)
            assert mode == 0o600, f"下载文件权限应为 0600，实际 {oct(mode)}"
        dl.stop_download(dl_id2)

    def test_new_parent_directories_are_private(self, tld_instance, base_url, tmp_download_dir, manifest):
        import os
        import stat

        if os.name != "posix":
            pytest.skip("目录权限测试仅适用于 POSIX")

        dl = tld_instance._dl
        nested_dir = tmp_download_dir / "created_by_downloader" / "sub"
        save_path = nested_dir / "nested.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for(
            lambda: save_path.exists() and md5_file(save_path) == expected,
            10,
        ), "应自动创建父目录并完成下载"
        for d in (tmp_download_dir / "created_by_downloader", nested_dir):
            mode = stat.S_IMODE(d.stat().st_mode)
            assert mode == 0o700, f"自动创建目录权限应为 0700，实际 {oct(mode)}"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestConcurrencyAndBackpressure:
    def test_concurrent_pause_resume_stop_race(self, tld_instance, base_url, tmp_download_dir):
        """并发 pause/resume/set_speed_limit/stop 压力测试：不应死锁、崩溃或泄漏句柄。"""
        dl = tld_instance._dl
        save_path = tmp_download_dir / "race_stress.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(save_path)],
            thread_count=4,
        )
        assert dl_id > 0
        assert dl.set_speed_limit(dl_id, 256 * 1024)
        assert dl.start_download_by_id(dl_id)

        errors: list[BaseException] = []

        def worker(kind: int):
            try:
                for _ in range(20):
                    if kind == 0:
                        dl.pause_download(dl_id)
                    elif kind == 1:
                        dl.resume_download(dl_id)
                    elif kind == 2:
                        dl.set_speed_limit(dl_id, 512 * 1024)
                    else:
                        dl.get_performance_stats(dl_id)
            except BaseException as exc:  # noqa: BLE001
                errors.append(exc)

        threads = [threading.Thread(target=worker, args=(i,)) for i in range(4)]
        for t in threads:
            t.start()
        time.sleep(0.2)
        assert dl.stop_download(dl_id)
        for t in threads:
            t.join(timeout=15)
            assert not t.is_alive(), "并发 pause/resume/stop 出现挂起/死锁"
        assert not errors, f"并发竞态线程出现异常: {errors}"
        # 已释放句柄再次操作不应崩溃，且应返回失败（-1 或 False）
        assert not dl.start_download_by_id(dl_id)

    def test_slow_callback_does_not_block_download_and_keeps_critical_events(
        self, tld_instance, base_url, tmp_download_dir, manifest
    ):
        """慢回调不阻塞下载且关键生命周期事件完整。

        说明：真正触发 4k+ 队列积压/背压丢弃的场景由 Rust 单测
        `send_message::tests::test_slow_callback_backpressure_keeps_critical_events`
        与 `test_blocking_callback_does_not_head_of_line_block_other_callbacks` 直接验证；
        本集成用例验证真实 DLL 路径下慢宿主回调不会阻塞下载且关键事件不丢。
        """
        events: list[str] = []
        lock = threading.Lock()

        def slow_callback(event, msg):
            if event.get("Type") in ("start", "startOne", "end", "endOne", "err"):
                with lock:
                    events.append(event.get("Type"))
            time.sleep(0.05)

        dl = tld_instance._dl
        save_path = tmp_download_dir / "slow_cb.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(save_path)],
            thread_count=4,
            callback=slow_callback,
        )
        assert dl_id > 0
        start = time.time()
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["medium_1mb.bin"]["md5"])
        assert _wait_for(
            lambda: save_path.exists() and md5_file(save_path) == expected,
            15,
        ), "慢回调不应阻塞下载完成"
        elapsed = time.time() - start
        assert elapsed < 12, f"下载被慢回调阻塞，耗时 {elapsed:.2f}s"

        # 等待关键生命周期事件全部投递（慢回调需要时间消费队列）
        assert _wait_for(
            lambda: "end" in events and "start" in events and "startOne" in events and "endOne" in events,
            20,
        ), f"关键事件缺失: {events}"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestStagedWriteAndRuntimeLimits:
    @staticmethod
    def _staging_files(directory: Path) -> list[Path]:
        return [p for p in directory.iterdir() if p.is_file() and p.name.endswith(".tldpart")]

    def test_overwrite_failure_does_not_destroy_existing_file(self, tld_instance, base_url, tmp_download_dir):
        """P1-2：默认覆盖必须走 staged 临时文件，失败/中断不截断旧文件且停止后清理临时文件。"""
        dl = tld_instance._dl
        target = tmp_download_dir / "keep_old.bin"
        target.write_bytes(b"old-content-must-survive")
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/large_10mb.bin"],
            save_paths=[str(target)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.set_speed_limit(dl_id, 200 * 1024)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(self._staging_files(tmp_download_dir)), 5), "应创建 staging 临时文件"
        time.sleep(0.4)
        assert target.read_bytes() == b"old-content-must-survive", "下载过程中不得截断/破坏旧文件"
        assert dl.stop_download(dl_id)
        time.sleep(0.2)
        assert target.read_bytes() == b"old-content-must-survive", "失败/取消后旧文件必须保持完整"
        assert not self._staging_files(tmp_download_dir), "stop 后应清理 staging 临时文件"

    def test_fail_if_exists_pause_resume_and_retry_compatible(
        self, tld_instance, base_url, tmp_download_dir, manifest
    ):
        """P1-2：FailIfExists 首次创建 staging 后暂停恢复/重试不得误报 Target file already exists。"""
        dl = tld_instance._dl
        expected = str(manifest["medium_1mb.bin"]["md5"])
        target = tmp_download_dir / "fail_exists_resume.bin"
        errors: list[str] = []

        def callback(event, msg):
            if event.get("Type") == "err":
                errors.append(str(msg.get("Error", "")))

        dl_id = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(target)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        assert dl.set_overwrite_policy(dl_id, "fail_if_exists")
        assert dl.set_retry_config(dl_id, max_retries=0)
        assert dl.set_speed_limit(dl_id, 300 * 1024)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(self._staging_files(tmp_download_dir)), 5)
        time.sleep(0.3)
        assert dl.pause_download(dl_id)
        assert not target.exists(), "暂停时最终目标不应出现"
        assert dl.resume_download(dl_id)
        assert _wait_for(
            lambda: target.exists() and md5_file(target) == expected,
            15,
        ), f"FailIfExists 下暂停恢复应完成下载: errors={errors}"
        assert not any("already exists" in e.lower() for e in errors), errors
        dl.stop_download(dl_id)

        # 重试场景：首次 GET 返回 500，重试成功后仍应完成且不报 already exists
        retry_errors: list[str] = []

        def retry_cb(event, msg):
            if event.get("Type") == "err":
                retry_errors.append(str(msg.get("Error", "")))

        target2 = tmp_download_dir / "fail_exists_retry.bin"
        expected_tiny = str(manifest["tiny_1kb.bin"]["md5"])
        dl_id2 = dl.get_downloader(
            urls=[f"{base_url}/flaky/tiny_1kb.bin"],
            save_paths=[str(target2)],
            thread_count=2,
            callback=retry_cb,
        )
        assert dl_id2 > 0
        assert dl.set_overwrite_policy(dl_id2, "fail_if_exists")
        assert dl.set_retry_config(dl_id2, max_retries=2, retry_delay_ms=50, max_retry_delay_ms=200)
        assert dl.start_download_by_id(dl_id2)
        assert _wait_for(
            lambda: target2.exists() and md5_file(target2) == expected_tiny,
            15,
        ), f"FailIfExists 下重试应成功: errors={retry_errors}"
        assert not any("already exists" in e.lower() for e in retry_errors), retry_errors
        dl.stop_download(dl_id2)

    def test_runtime_speed_limit_change_takes_effect(self, tld_instance, base_url, tmp_download_dir, manifest):
        """P2-6：运行中 set_speed_limit 1 -> 0 立即解除限速（旧实现会长时间卡住）。"""
        dl = tld_instance._dl
        target = tmp_download_dir / "speed_runtime.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(target)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.set_retry_config(dl_id, max_retries=0)
        assert dl.set_speed_limit(dl_id, 1)
        assert dl.start_download_by_id(dl_id)
        time.sleep(0.8)
        assert not target.exists(), "1 B/s 限速下不应很快完成"
        assert dl.set_speed_limit(dl_id, 0)
        expected = str(manifest["medium_1mb.bin"]["md5"])
        assert _wait_for(
            lambda: target.exists() and md5_file(target) == expected,
            10,
        ), "运行中解除限速后应迅速完成下载"
        dl.stop_download(dl_id)

    def test_slow_download_reports_nonzero_progress_updates(self, tld_instance, base_url, tmp_download_dir, manifest):
        """P2-6：慢速下载期间进度事件应及时上报非零 Downloaded，而不是长时间显示 0。"""
        dl = tld_instance._dl
        target = tmp_download_dir / "slow_progress.bin"
        updates: list[int] = []

        def callback(event, msg):
            if event.get("Type") == "update":
                try:
                    updates.append(int(msg.get("Downloaded", 0) or 0))
                except (TypeError, ValueError):
                    pass

        dl_id = dl.get_downloader(
            urls=[f"{base_url}/medium_1mb.bin"],
            save_paths=[str(target)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        assert dl.set_retry_config(dl_id, max_retries=0)
        assert dl.set_speed_limit(dl_id, 150 * 1024)
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["medium_1mb.bin"]["md5"])
        assert _wait_for(lambda: target.exists() and md5_file(target) == expected, 20)
        dl.stop_download(dl_id)
        assert updates, "慢速下载应产生 update 进度事件"
        assert max(updates) > 0, f"慢速下载进度不应一直为 0: {updates[:10]}"

    def test_resume_after_completion_does_not_duplicate_end(self, tld_instance, base_url, tmp_download_dir, manifest):
        """P2-7：下载完成后再 resume_download 不应重复发送 end。"""
        dl = tld_instance._dl
        target = tmp_download_dir / "resume_finished.bin"
        events: list[str] = []

        def callback(event, msg):
            events.append(event.get("Type", ""))

        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(target)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: "end" in events and target.exists(), 10)
        assert events.count("end") == 1
        time.sleep(0.3)
        dl.resume_download(dl_id)
        time.sleep(0.8)
        assert events.count("end") == 1, f"完成后 resume 不应重复发送 end: {events}"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestEmptyFileDownload:
    def test_zero_byte_file_succeeds(self, tld_instance, base_url, tmp_download_dir):
        errors, callback = _collect_errors()
        save_path = tmp_download_dir / "empty.bin"
        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/empty"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: save_path.exists(), 10), "空文件应创建目标文件"
        time.sleep(0.5)
        assert save_path.stat().st_size == 0
        assert not errors, f"空文件下载不应报错: {errors}"
        dl.stop_download(dl_id)
