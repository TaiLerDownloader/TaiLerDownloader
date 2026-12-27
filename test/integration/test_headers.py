"""自定义 Headers 功能测试 — 需要 DLL 和本地测试服务器。"""

from __future__ import annotations

import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


@pytest.mark.integration
class TestGlobalHeaders:
    def test_set_global_headers(self, tld_instance, base_url, tmp_download_dir, manifest, test_server):
        # /auth 要求 X-Token: secret，HEAD 和 GET 都必须携带该 header
        url = f"{base_url}/auth/tiny_1kb.bin"
        save_path = str(tmp_download_dir / "global_headers.bin")
        log_start = len(test_server.request_log)

        headers = {
            "X-Token": "secret",
            "X-Custom-Header": "custom-value",
        }

        dl = tld_instance._dl
        dl_id = dl.start_download(
            urls=[url],
            save_paths=[save_path],
            thread_count=2,
            headers=headers,
        )
        assert dl_id > 0
        time.sleep(3)

        filepath = Path(save_path)
        assert filepath.exists(), "鉴权下载文件应创建成功"
        assert md5_file(filepath) == str(manifest["tiny_1kb.bin"]["md5"])

        requests = [r for r in test_server.request_log[log_start:] if r["path"].startswith("/auth/")]
        methods = {r["method"] for r in requests}
        assert "HEAD" in methods and "GET" in methods, f"HEAD/GET 都应请求服务端: {methods}"
        for r in requests:
            assert r["headers"].get("x-token") == "secret"
            assert r["headers"].get("x-custom-header") == "custom-value"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestTaskHeaders:
    def test_set_task_headers(self, tld_instance, base_url, tmp_download_dir, manifest, test_server):
        url = f"{base_url}/auth/tiny_1kb.bin"
        save_path = str(tmp_download_dir / "task_headers.bin")
        log_start = len(test_server.request_log)

        task_headers = [{"X-Token": "secret", "X-Task-Header": "task-value"}]

        dl = tld_instance._dl
        dl_id = dl.start_download(
            urls=[url],
            save_paths=[save_path],
            thread_count=2,
            task_headers=task_headers,
        )
        assert dl_id > 0
        time.sleep(3)

        filepath = Path(save_path)
        assert filepath.exists()
        assert md5_file(filepath) == str(manifest["tiny_1kb.bin"]["md5"])

        requests = [r for r in test_server.request_log[log_start:] if r["path"].startswith("/auth/")]
        assert requests, "应记录到请求"
        for r in requests:
            assert r["headers"].get("x-token") == "secret"
            assert r["headers"].get("x-task-header") == "task-value"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestCombinedHeaders:
    def test_combined_headers(self, tld_instance, base_url, tmp_download_dir, manifest, test_server):
        urls = [f"{base_url}/auth/tiny_1kb.bin", f"{base_url}/auth/tiny_1kb.bin"]
        save_paths = [
            str(tmp_download_dir / "combined_1.bin"),
            str(tmp_download_dir / "combined_2.bin"),
        ]
        log_start = len(test_server.request_log)

        global_headers = {"X-Global": "global-value", "X-Token": "secret"}
        task_headers = [
            {"X-Task": "task-value-1"},
            {"X-Task": "task-value-2"},
        ]

        dl = tld_instance._dl
        dl_id = dl.start_download(
            urls=urls,
            save_paths=save_paths,
            thread_count=2,
            headers=global_headers,
            task_headers=task_headers,
        )
        assert dl_id > 0
        time.sleep(5)

        for path in save_paths:
            assert Path(path).exists()
            assert md5_file(path) == str(manifest["tiny_1kb.bin"]["md5"])

        requests = [r for r in test_server.request_log[log_start:] if r["path"].startswith("/auth/")]
        assert any(r["headers"].get("x-global") == "global-value" for r in requests)
        assert any(r["headers"].get("x-task") in ("task-value-1", "task-value-2") for r in requests)
        dl.stop_download(dl_id)
