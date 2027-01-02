"""协议路由真实 DLL 行为测试（替代原 Python 逻辑副本）。

通过真实动态库 + 本地测试服务器验证路由结果：
- HTTP / Metalink (.meta4) 能下载成功且内容正确；
- FTP/SFTP 即便文件名以 .torrent/.meta4 结尾也不会被后缀优先路由误伤；
- ED2K 危险 hash 由 ED2K 下载器拒绝；
- 未知 scheme 走 HTTP 回退并明确报错。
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
class TestProtocolRouting:
    def test_http_route_downloads_actual_file(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "route_http.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == str(manifest["tiny_1kb.bin"]["md5"]), 10)
        dl.stop_download(dl_id)

    def test_meta4_route_uses_metalink_downloader(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "route_meta4.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/test.meta4"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == expected, 10), (
            "meta4 应经 Metalink 下载镜像内容，而不是把原始 XML 当普通文件保存"
        )
        assert not save_path.read_bytes().lstrip().startswith(b"<"), "保存内容不应是原始 meta4 XML"
        dl.stop_download(dl_id)

    def test_ftp_suffix_torrent_is_not_hijacked_by_torrent_router(self, tld_instance, tmp_download_dir):
        errors, callback = _collect_errors()
        dl = tld_instance._dl
        save_path = tmp_download_dir / "ftp_torrent_suffix.bin"
        dl_id = dl.get_downloader(
            urls=["ftp://127.0.0.1:1/file.torrent"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        joined = " ".join(errors).lower()
        assert "ftp" in joined or "connection" in joined, errors
        assert "unsupported bt" not in joined, f"FTP .torrent 不应进入 BitTorrent 下载器: {errors}"
        assert not save_path.exists()
        dl.stop_download(dl_id)

    def test_sftp_suffix_meta4_is_not_hijacked_by_metalink_router(self, tld_instance, tmp_download_dir):
        errors, callback = _collect_errors()
        dl = tld_instance._dl
        save_path = tmp_download_dir / "sftp_meta4_suffix.bin"
        dl_id = dl.get_downloader(
            urls=["sftp://user@127.0.0.1:1/a.meta4"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        joined = " ".join(errors).lower()
        assert "ssh" in joined or "sftp" in joined or "connect" in joined, errors
        assert "metalink" not in joined, f"SFTP .meta4 不应进入 Metalink 解析器: {errors}"
        assert not save_path.exists()
        dl.stop_download(dl_id)

    def test_ed2k_route_rejects_bad_hash(self, tld_instance, tmp_download_dir):
        errors, callback = _collect_errors()
        dl = tld_instance._dl
        save_path = tmp_download_dir / "route_ed2k.bin"
        bad_hash = "../" * 10 + "AB"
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
        dl.stop_download(dl_id)

    def test_unknown_scheme_falls_back_to_http_with_error(self, tld_instance, tmp_download_dir):
        errors, callback = _collect_errors()
        dl = tld_instance._dl
        save_path = tmp_download_dir / "route_gopher.bin"
        dl_id = dl.get_downloader(
            urls=["gopher://127.0.0.1:1/file"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("scheme" in e.lower() or "gopher" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)
