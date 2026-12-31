"""反复创建/停止/销毁下载器稳定性测试 — 需要 DLL 和测试服务器。"""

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


@pytest.mark.integration
class TestRepeatedCreateDestroy:
    @pytest.mark.parametrize("iteration", range(5))
    def test_repeated_create_destroy(
        self, iteration: int, dll_path, base_url, tmp_download_dir, manifest
    ):
        from scripts.tld_interface import TLDownloader

        url = f"{base_url}/tiny_1kb.bin"
        save_path = tmp_download_dir / f"repeat_{iteration}.bin"
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        events: list[str] = []

        with TLDownloader(dll_path=dll_path) as dl:
            def callback(event, msg):
                events.append(event.get("Type", ""))

            dl_id = dl.get_downloader(
                urls=[url],
                save_paths=[str(save_path)],
                thread_count=2,
                callback=callback,
            )
            assert dl_id > 0
            dl.set_retry_config(dl_id, max_retries=0)
            assert dl.start_download_by_id(dl_id), f"第 {iteration} 次启动失败"
            completed = _wait_for(
                lambda: save_path.exists()
                and md5_file(save_path) == expected
                and "end" in events,
                timeout=10,
            )
            assert completed, f"第 {iteration} 次下载未完整完成: events={events}"
            assert md5_file(save_path) == expected
            assert dl.stop_download(dl_id), f"第 {iteration} 次 stop 失败"
            # 已停止并释放句柄后不可再次启动
            assert not dl.start_download_by_id(dl_id), "已 stop 的句柄不应再次启动"
