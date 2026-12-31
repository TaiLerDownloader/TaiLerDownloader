"""并发多下载器稳定性测试 — 需要 DLL 和测试服务器。"""

from __future__ import annotations

import threading
import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


def _wait_for(predicate, timeout: float = 20.0, interval: float = 0.05) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(interval)
    return bool(predicate())


@pytest.mark.integration
class TestConcurrentDownloaders:
    def test_concurrent_three_downloaders(self, dll_path, base_url, tmp_download_dir, manifest):
        from scripts.tld_interface import TLDownloader

        files = ["tiny_1kb.bin", "small_100kb.bin", "medium_1mb.bin"]
        results: list[bool] = [False] * len(files)
        errors: list[str] = []
        lock = threading.Lock()
        stopped_flags: list[bool] = [False] * len(files)

        def download_one(filename: str, idx: int):
            url = f"{base_url}/{filename}"
            save_path = tmp_download_dir / f"concurrent_{idx}_{filename}"
            expected = str(manifest[filename]["md5"])
            event_types: list[str] = []
            try:
                with TLDownloader(dll_path=dll_path) as dl:
                    def callback(event, msg):
                        event_types.append(event.get("Type", ""))

                    dl_id = dl.get_downloader(
                        urls=[url],
                        save_paths=[str(save_path)],
                        thread_count=2,
                        callback=callback,
                    )
                    if dl_id <= 0:
                        raise RuntimeError(f"get_downloader 失败: {dl_id}")
                    dl.set_retry_config(dl_id, max_retries=0)
                    started = dl.start_download_by_id(dl_id)
                    if not started:
                        raise RuntimeError("start_download_by_id 失败")
                    completed = _wait_for(
                        lambda: save_path.exists()
                        and md5_file(save_path) == expected
                        and "endOne" in event_types,
                        timeout=20,
                    )
                    stopped_flags[idx] = bool(dl.stop_download(dl_id))
                    with lock:
                        results[idx] = completed and md5_file(save_path) == expected
                        if not results[idx]:
                            errors.append(
                                f"{filename}: completed={completed}, events={event_types}, "
                                f"size={save_path.stat().st_size if save_path.exists() else 0}"
                            )
            except Exception as exc:  # noqa: BLE001
                with lock:
                    results[idx] = False
                    errors.append(f"{filename}: {exc!r}")

        threads = [
            threading.Thread(target=download_one, args=(f, i))
            for i, f in enumerate(files)
        ]

        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=30)
            assert not t.is_alive(), "并发下载线程出现挂起"

        assert all(results), f"并发下载结果: {results}, errors: {errors}"
        assert all(stopped_flags), f"每个下载器都应显式 stop 成功: {stopped_flags}"
