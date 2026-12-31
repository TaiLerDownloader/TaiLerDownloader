"""Unicode 文件名兼容性测试 — 需要 DLL 和测试服务器。"""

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
class TestUnicodeFilename:
    @pytest.mark.parametrize(
        "filename",
        [
            "下载测试_文件名.bin",
            "日本語のテスト.bin",
            "test (1) [test] - 副本.bin",
        ],
    )
    def test_unicode_and_special_filenames(self, tld_instance, base_url, tmp_download_dir, manifest, filename):
        url = f"{base_url}/tiny_1kb.bin"
        save_path = tmp_download_dir / filename
        expected = str(manifest["tiny_1kb.bin"]["md5"])
        events: list[str] = []
        errors: list[str] = []

        def callback(event, msg):
            et = event.get("Type", "")
            events.append(et)
            if et == "err":
                errors.append(str(msg.get("Error", "")))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)
        assert _wait_for(lambda: save_path.exists() and md5_file(save_path) == expected, 10), (
            f"Unicode 文件名下载未完成: filename={filename}, events={events}, errors={errors}"
        )
        assert save_path.stat().st_size == 1024
        assert not errors, errors
        assert dl.stop_download(dl_id)
