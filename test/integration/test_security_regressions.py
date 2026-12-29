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
