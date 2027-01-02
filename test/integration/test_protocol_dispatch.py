"""协议分派集成测试 — 通过真实 DLL 行为验证每个任务按协议路由。

不再仅断言 get_downloader 返回正数 ID：
- HTTP/HTTPS 及 .meta4 通过真实下载结果验证路由；
- .torrent/magnet 在启用 block_private 时由 Torrent 下载器快速拒绝（证明路由到 Torrent 而非 HTTP）；
- 混合协议批次（.meta4 + HTTP + FTP）逐任务选择下载器，FTP 失败不影响其他任务；
- 无效参数与未知协议回退行为验证。
"""

from __future__ import annotations

import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


def _wait_for(predicate, timeout: float = 12.0, interval: float = 0.05) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(interval)
    return bool(predicate())


def _collect(events: list[str], errors: list[str]):
    def callback(event, msg):
        et = event.get("Type", "")
        events.append(et)
        if et == "err":
            errors.append(str(msg.get("Error", "")))

    return callback


@pytest.mark.integration
class TestProtocolDispatch:
    """验证各协议的下载器路由行为。"""

    def test_http_dispatch_downloads_file(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "http_dispatch.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == str(manifest["tiny_1kb.bin"]["md5"]), 10)
        dl.stop_download(dl_id)

    def test_meta4_dispatch_downloads_mirror_payload(self, tld_instance, base_url, tmp_download_dir, manifest):
        dl = tld_instance._dl
        save_path = tmp_download_dir / "meta4_dispatch.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/test.meta4"],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == expected, 10)
        assert not save_path.read_bytes().lstrip().startswith(b"<")
        dl.stop_download(dl_id)

    def test_torrent_dispatch_reaches_torrent_downloader(self, tld_instance, base_url, tmp_download_dir):
        errors: list[str] = []
        dl = tld_instance._dl
        save_path = tmp_download_dir / "torrent_dispatch.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/test_tiny.torrent"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=_collect([], errors),
        )
        assert dl_id > 0
        # 启用私网封禁时 Torrent 下载器应快速 fail-closed（证明路由到 Torrent 而不是 HTTP 直接下载 .torrent 文件）
        assert dl.set_block_private_hosts(dl_id, True)
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10), "应产生 Torrent 策略拒绝错误"
        assert any("cannot be constrained" in e for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)

    def test_magnet_dispatch_reaches_torrent_downloader(self, tld_instance, tmp_download_dir):
        errors: list[str] = []
        dl = tld_instance._dl
        save_path = tmp_download_dir / "magnet_dispatch.bin"
        dl_id = dl.get_downloader(
            urls=["magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&dn=test"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=_collect([], errors),
        )
        assert dl_id > 0
        assert dl.set_block_private_hosts(dl_id, True)
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("cannot be constrained" in e for e in errors), errors
        dl.stop_download(dl_id)

    def test_ftp_suffix_torrent_and_sftp_suffix_meta4_route_by_scheme(self, tld_instance, tmp_download_dir):
        dl = tld_instance._dl
        for idx, (url, expected_kw) in enumerate([
            ("ftp://127.0.0.1:1/file.torrent", ("ftp", "connection")),
            ("sftp://user@127.0.0.1:1/file.meta4", ("ssh", "sftp", "connect")),
        ]):
            errors: list[str] = []
            save_path = tmp_download_dir / f"suffix_route_{idx}.bin"
            dl_id = dl.get_downloader(
                urls=[url],
                save_paths=[str(save_path)],
                thread_count=2,
                callback=_collect([], errors),
            )
            assert dl_id > 0
            dl.set_retry_config(dl_id, max_retries=0)
            assert dl.start_download_by_id(dl_id)
            assert _wait_for(lambda: bool(errors), 10), url
            joined = " ".join(errors).lower()
            assert any(k in joined for k in expected_kw), errors
            assert not save_path.exists()
            dl.stop_download(dl_id)

    def test_ed2k_dispatch_rejects_bad_hash(self, tld_instance, tmp_download_dir):
        errors: list[str] = []
        dl = tld_instance._dl
        save_path = tmp_download_dir / "ed2k_dispatch.bin"
        bad_hash = "../" * 10 + "AB"
        dl_id = dl.get_downloader(
            urls=[f"ed2k://|file|test.iso|1024|{bad_hash}|/"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=_collect([], errors),
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("ed2k" in e.lower() or "hash" in e.lower() for e in errors), errors
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestMixedProtocolBatch:
    def test_sequential_mixed_batch_routes_each_task(
        self, tld_instance, base_url, tmp_download_dir, manifest
    ):
        """P1-1：混合协议批次按任务逐个路由（meta4 不被当普通文件、FTP 走 FTP 下载器）。"""
        dl = tld_instance._dl
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        meta4_save = tmp_download_dir / "batch_meta4.bin"
        http_save = tmp_download_dir / "batch_http.bin"
        ftp_save = tmp_download_dir / "batch_ftp.bin"
        events: list[str] = []
        errors: list[str] = []
        dl_id = dl.get_downloader(
            urls=[
                f"{base_url}/test.meta4",
                f"{base_url}/tiny_1kb.bin",
                "ftp://127.0.0.1:1/never.bin",
            ],
            save_paths=[str(meta4_save), str(http_save), str(ftp_save)],
            thread_count=2,
            callback=_collect(events, errors),
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(
            lambda: meta4_save.exists() and http_save.exists() and bool(errors) and "end" in events,
            15,
        ), f"混合批次未完成: events={events}, errors={errors}"
        assert md5_file(meta4_save) == expected, "meta4 任务应下载镜像目标内容"
        assert not meta4_save.read_bytes().lstrip().startswith(b"<"), "meta4 不应被保存为原始 XML"
        assert md5_file(http_save) == expected
        assert not ftp_save.exists(), "FTP 失败任务不应创建目标文件"
        assert any("ftp" in e.lower() or "connection" in e.lower() for e in errors), errors
        assert not any("metalink" in e.lower() for e in errors), errors
        assert events.count("startOne") == 3, f"三个任务都应有 startOne: {events}"
        dl.stop_download(dl_id)

    def test_parallel_mixed_batch_routes_each_task(
        self, tld_instance, base_url, tmp_download_dir, manifest
    ):
        dl = tld_instance._dl
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        meta4_save = tmp_download_dir / "batch_par_meta4.bin"
        http_save = tmp_download_dir / "batch_par_http.bin"
        dl_id = dl.get_downloader(
            urls=[f"{base_url}/test.meta4", f"{base_url}/tiny_1kb.bin"],
            save_paths=[str(meta4_save), str(http_save)],
            thread_count=2,
        )
        assert dl_id > 0
        assert dl.start_multiple_downloads_by_id(dl_id)
        assert _wait_for(
            lambda: meta4_save.exists()
            and http_save.exists()
            and md5_file(meta4_save) == expected
            and md5_file(http_save) == expected,
            12,
        )
        assert not meta4_save.read_bytes().lstrip().startswith(b"<")
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestProtocolDispatchInvalid:
    def test_empty_urls_returns_minus_one(self, tld_instance):
        dl = tld_instance._dl
        assert dl.get_downloader(urls=[], save_paths=[]) == -1

    def test_unknown_protocol_falls_back_and_reports_scheme_error(self, tld_instance, tmp_download_dir):
        errors: list[str] = []
        dl = tld_instance._dl
        save_path = tmp_download_dir / "unknown_protocol.bin"
        dl_id = dl.get_downloader(
            urls=["gopher://127.0.0.1:1/file"],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=_collect([], errors),
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: bool(errors), 10)
        assert any("scheme" in e.lower() or "gopher" in e.lower() for e in errors), errors
        assert not save_path.exists()
        dl.stop_download(dl_id)
