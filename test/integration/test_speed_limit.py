"""速度限制功能测试 — 需要 DLL 和本地测试服务器。"""

from __future__ import annotations

import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


@pytest.mark.integration
class TestSpeedLimit:
    def test_set_speed_limit(self, tld_instance, base_url, tmp_download_dir, manifest):
        # 1MB 文件限制 256KB/s，理论耗时约 4s
        url = f"{base_url}/medium_1mb.bin"
        save_path = str(tmp_download_dir / "speed_limit.bin")

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[save_path],
            thread_count=8,
            chunk_size_mb=2,
        )
        assert dl_id > 0

        result = dl.set_speed_limit(dl_id, 256 * 1024)
        assert result, "设置速度限制失败"

        start = time.time()
        dl.start_download_by_id(dl_id)

        deadline = time.time() + 15
        while time.time() < deadline:
            if Path(save_path).exists() and Path(save_path).stat().st_size == 1024 * 1024:
                if md5_file(save_path) == str(manifest["medium_1mb.bin"]["md5"]):
                    break
            time.sleep(0.1)
        else:
            pytest.fail("限速下载未在超时时间内完成")

        elapsed = time.time() - start
        assert elapsed >= 3.0, f"限速 256KB/s 下载 1MB 耗时仅 {elapsed:.2f}s，限速未生效"
        assert md5_file(save_path) == str(manifest["medium_1mb.bin"]["md5"])
        dl.stop_download(dl_id)

    def test_set_speed_limit_zero(self, tld_instance, base_url, tmp_download_dir, manifest):
        """0 表示不限速。"""
        url = f"{base_url}/medium_1mb.bin"
        save_path = str(tmp_download_dir / "no_limit.bin")

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[save_path],
            thread_count=4,
        )
        assert dl_id > 0

        result = dl.set_speed_limit(dl_id, 0)
        assert result, "设置不限速失败"

        dl.start_download_by_id(dl_id)
        deadline = time.time() + 10
        while time.time() < deadline:
            if Path(save_path).exists() and md5_file(save_path) == str(manifest["medium_1mb.bin"]["md5"]):
                break
            time.sleep(0.1)
        else:
            pytest.fail("不限速下载未完成")
        assert md5_file(save_path) == str(manifest["medium_1mb.bin"]["md5"])
        dl.stop_download(dl_id)
