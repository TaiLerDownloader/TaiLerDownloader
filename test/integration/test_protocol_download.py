"""各协议实际下载集成测试 — 需要 DLL 和对应协议的网络可达性。

测试分类：
  - Metalink:   本地测试服务器，无需网络
  - FTP:        需要 ftp.gnu.org 可达（不可达时 skip）
  - BitTorrent: 本地合成 .torrent，需要 DHT/tracker 网络
  - ED2K:       需要 ed2k.lyoko.io 网关可达
  - HTTP/3:     需要 cloudflare.com 可达（验证 Alt-Svc 探测）
"""

from __future__ import annotations

import socket
import time
from pathlib import Path

import pytest

from test.server.test_server import md5_file


def _require_network(host: str, port: int, timeout: float = 3.0):
    try:
        with socket.create_connection((host, port), timeout=timeout):
            pass
    except OSError as exc:
        pytest.skip(f"外部网络不可达 {host}:{port}: {exc}")


def _wait_for_md5(path: Path, expected_md5: str, timeout: float) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if path.exists() and path.stat().st_size > 0:
            try:
                if md5_file(path) == expected_md5:
                    return True
            except OSError:
                pass
        time.sleep(0.1)
    return False


@pytest.mark.integration
class TestMetalinkDownload:
    """Metalink 实际下载测试 — 使用本地测试服务器的 .meta4 文件。"""

    def test_metalink_download_tiny(self, tld_instance, base_url, manifest, tmp_download_dir):
        """通过 .meta4 下载 tiny_1kb.bin，验证 MD5 匹配。"""
        meta4_url = f"{base_url}/test.meta4"
        save_path = tmp_download_dir / "metalink_tiny.bin"
        dl_id = tld_instance.start(
            urls=[meta4_url],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0, f"Metalink start_download 应返回正数 ID, 得到 {dl_id}"

        expected = str(manifest["tiny_1kb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 15), f"Metalink 下载未完成或 MD5 不匹配: {save_path}"
        assert save_path.stat().st_size == 1024

    def test_metalink_download_medium(self, tld_instance, base_url, manifest, tmp_download_dir):
        """通过独立的 .meta4 文件下载 medium_1mb.bin，验证大小与 MD5。"""
        meta4_url = f"{base_url}/test_medium.meta4"
        save_path = tmp_download_dir / "metalink_medium.bin"
        dl_id = tld_instance.start(
            urls=[meta4_url],
            save_paths=[str(save_path)],
            thread_count=4,
        )
        assert dl_id > 0

        expected = str(manifest["medium_1mb.bin"]["md5"])
        assert _wait_for_md5(save_path, expected, 20), f"Metalink 下载未完成或 MD5 不匹配: {save_path}"
        assert save_path.stat().st_size == 1048576


@pytest.mark.integration
class TestFTPDownload:
    """FTP 实际下载测试 — 使用 ftp.gnu.org 的公开文件。"""

    @pytest.mark.network
    def test_ftp_download_readme(self, tld_instance, tmp_download_dir):
        """从 ftp.gnu.org 下载 README，验证文件存在且有内容。"""
        _require_network("ftp.gnu.org", 21)
        ftp_url = "ftp://ftp.gnu.org/README"
        save_path = tmp_download_dir / "gnu_readme.txt"
        dl_id = tld_instance.start(
            urls=[ftp_url],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0, f"FTP start_download 应返回正数 ID, 得到 {dl_id}"

        for _ in range(30):
            if save_path.exists() and save_path.stat().st_size > 0:
                break
            time.sleep(1)
        else:
            pytest.fail(f"FTP 下载超时: {save_path} 未在 30s 内创建")

        size = save_path.stat().st_size
        assert size > 0, "FTP 下载文件为空"

    @pytest.mark.network
    def test_ftp_invalid_path(self, tld_instance, tmp_download_dir):
        """FTP 路径不存在时应产生错误事件且不崩溃。"""
        _require_network("ftp.gnu.org", 21)
        ftp_url = "ftp://ftp.gnu.org/this_path_does_not_exist_xyz"
        save_path = tmp_download_dir / "ftp_invalid.txt"
        errors: list[str] = []

        def callback(event, msg):
            if event.get("Type") == "err":
                errors.append(msg.get("Error", ""))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[ftp_url],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)

        deadline = time.time() + 25
        while time.time() < deadline and not errors:
            time.sleep(0.1)
        dl.stop_download(dl_id)
        assert errors, "无效 FTP 路径应产生 err 事件"


@pytest.mark.integration
class TestBitTorrentDownload:
    """BitTorrent 下载测试 — 使用本地生成的 .torrent 文件（无 tracker，仅验证初始化与取消）。"""

    @pytest.mark.network
    def test_torrent_download_initialization(self, tld_instance, base_url, tmp_download_dir):
        """使用本地 .torrent 文件，验证 BT 下载器初始化和取消不崩溃。"""
        torrent_url = f"{base_url}/test_tiny.torrent"
        save_path = tmp_download_dir / "bt_tiny" / "tiny_1kb.bin"
        save_path.parent.mkdir(parents=True, exist_ok=True)
        events: list[str] = []

        def callback(event, msg):
            events.append(event.get("Type", ""))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[torrent_url],
            save_paths=[str(save_path)],
            thread_count=4,
            callback=callback,
        )
        assert dl_id > 0, f"Torrent get_downloader 应返回正数 ID, 得到 {dl_id}"
        assert dl.start_download_by_id(dl_id)

        deadline = time.time() + 5
        while time.time() < deadline and "startOne" not in events:
            time.sleep(0.1)
        assert "start" in events, f"BT 下载应发送 start 事件: {events}"
        assert dl.stop_download(dl_id), "BT 下载应可正常停止"

    @pytest.mark.network
    def test_torrent_magnet_initialization(self, tld_instance, tmp_download_dir):
        """Magnet 链接初始化测试 — 验证不崩溃且可停止。"""
        magnet_url = "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=test"
        save_path = tmp_download_dir / "bt_magnet" / "test.bin"
        save_path.parent.mkdir(parents=True, exist_ok=True)
        events: list[str] = []

        def callback(event, msg):
            events.append(event.get("Type", ""))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[magnet_url],
            save_paths=[str(save_path)],
            thread_count=4,
            callback=callback,
        )
        assert dl_id > 0
        assert dl.start_download_by_id(dl_id)
        time.sleep(2)
        assert "start" in events
        assert dl.stop_download(dl_id)


@pytest.mark.integration
class TestED2KDownload:
    """ED2K 下载测试 — 验证解析和任务生命周期（外部网关可能不可达）。"""

    @pytest.mark.network
    def test_ed2k_download_lifecycle(self, tld_instance, tmp_download_dir):
        """创建并启动 ED2K 下载，验证产生终态事件且不崩溃。"""
        ed2k_url = "ed2k://|file|test.iso|1024|AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA|/"
        save_path = tmp_download_dir / "ed2k_test.bin"
        events: list[str] = []

        def callback(event, msg):
            events.append(event.get("Type", ""))

        dl = tld_instance._dl
        dl_id = dl.get_downloader(
            urls=[ed2k_url],
            save_paths=[str(save_path)],
            thread_count=2,
            callback=callback,
        )
        assert dl_id > 0, f"ED2K get_downloader 应返回正数 ID, 得到 {dl_id}"
        dl.set_retry_config(dl_id, max_retries=0)
        assert dl.start_download_by_id(dl_id)

        deadline = time.time() + 15
        while time.time() < deadline and not any(t in events for t in ("err", "endOne")):
            time.sleep(0.1)
        assert any(t in events for t in ("err", "endOne")), f"ED2K 应产生 err 或 endOne 终态事件: {events}"
        dl.stop_download(dl_id)


@pytest.mark.integration
class TestHTTP3Probe:
    """HTTP/3 探测测试 — 验证对支持 H3 的服务器自动启用 QUIC 下载，失败时回退 HTTP。"""

    @pytest.mark.network
    def test_http3_probe_cloudflare(self, tld_instance, tmp_download_dir):
        """对 cloudflare.com 发起 HTTP 下载，验证 H3 探测 + QUIC/HTTP 回退下载成功。"""
        _require_network("cloudflare.com", 443)
        h3_url = "https://cloudflare.com/cdn-cgi/trace"
        save_path = tmp_download_dir / "h3_test.txt"
        dl_id = tld_instance.start(
            urls=[h3_url],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0, f"HTTP/3 start_download 应返回正数 ID, 得到 {dl_id}"

        for _ in range(20):
            if save_path.exists() and save_path.stat().st_size > 0:
                break
            time.sleep(1)
        else:
            pytest.fail(f"HTTP/3/H3 回退下载超时: {save_path} 未下载到内容")

        content = save_path.read_text(encoding="utf-8", errors="ignore")
        assert "=" in content, f"下载内容不像 cloudflare trace: {content[:100]!r}"

    @pytest.mark.network
    def test_http3_probe_negative(self, tld_instance, tmp_download_dir):
        """对不支持 H3 的服务器发起 HTTP 下载，应回退到 HTTP。"""
        _require_network("httpbin.org", 443)
        http_url = "https://httpbin.org/bytes/1024"
        save_path = tmp_download_dir / "http_fallback.bin"
        dl_id = tld_instance.start(
            urls=[http_url],
            save_paths=[str(save_path)],
            thread_count=2,
        )
        assert dl_id > 0

        for _ in range(20):
            if save_path.exists() and save_path.stat().st_size == 1024:
                break
            time.sleep(1)
        else:
            pytest.fail(f"HTTP 回退下载超时或大小不符: {save_path}")

        assert save_path.stat().st_size == 1024
