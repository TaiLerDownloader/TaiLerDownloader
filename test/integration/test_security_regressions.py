"""安全与缺陷加固回归测试（2026-12-28）。

覆盖：URL/代理/回调地址 scheme 校验、超限文件大小拒绝、响应体越界、
Metalink 描述文件限流、挂起响应取消、FTPS 明文降级拒绝、
ED2K 危险 hash 拒绝、Range 自定义 header 覆盖修复。
"""

from __future__ import annotations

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
