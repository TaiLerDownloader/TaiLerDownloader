"""代理功能测试 — 需要 DLL 和本地测试服务器。"""

from __future__ import annotations

import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


@pytest.mark.integration
class TestProxy:
    def test_set_proxy(self, tld_instance, base_url, tmp_download_dir):
        # 设置不可达代理后下载本地文件应失败并上报 err 事件
        url = f"{base_url}/tiny_1kb.bin"
        save_path = str(tmp_download_dir / "proxy_test.bin")
        errors: list[str] = []

        def callback(event, msg):
            if event.get("Type") == "err":
                errors.append(msg.get("Error", ""))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[save_path],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)

        result = dl.set_proxy(dl_id, "http://127.0.0.1:1")
        assert result, "设置代理失败"

        dl.start_download_by_id(dl_id)
        deadline = time.time() + 10
        while time.time() < deadline and not errors:
            time.sleep(0.1)

        assert errors, "使用不可达代理应产生错误事件"
        assert not (Path(save_path).exists() and Path(save_path).stat().st_size == 1024), "不应绕过代理下载成功"
        dl.stop_download(dl_id)

    def test_disable_proxy(self, tld_instance, base_url, tmp_download_dir, manifest):
        url = f"{base_url}/tiny_1kb.bin"
        save_path = str(tmp_download_dir / "no_proxy_test.bin")

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[url],
            save_paths=[save_path],
            thread_count=2,
        )
        assert dl_id > 0

        result = dl.set_proxy(dl_id, None)
        assert result, "禁用代理失败"

        dl.start_download_by_id(dl_id)
        deadline = time.time() + 10
        while time.time() < deadline:
            if Path(save_path).exists() and md5_file(save_path) == str(manifest["tiny_1kb.bin"]["md5"]):
                break
            time.sleep(0.1)
        else:
            pytest.fail("禁用代理后下载未完成")
        assert md5_file(save_path) == str(manifest["tiny_1kb.bin"]["md5"])
        dl.stop_download(dl_id)
