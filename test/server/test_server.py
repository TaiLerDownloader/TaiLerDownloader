"""
TLD 本地测试 HTTP 服务器 — pytest fixture 友好版本
支持 Range 请求 / HEAD / Content-Length，自动生成确定性测试文件 + MD5 manifest。

所有生成文件都放在每次启动创建的临时目录中，不会修改仓库内受跟踪的文件；
默认绑定随机空闲端口，避免与宿主环境代理/其他服务冲突。
"""

from __future__ import annotations

import hashlib
import json
import shutil
import socket
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urlparse


def _bencode(value: bytes | int | str | list | dict) -> bytes:
    """Minimal bencode encoder for .torrent file generation."""
    if isinstance(value, int):
        encoded = f"i{value}e".encode()
    elif isinstance(value, bytes):
        encoded = f"{len(value)}:".encode() + value
    elif isinstance(value, str):
        encoded = _bencode(value.encode())
    elif isinstance(value, list):
        encoded = b"l" + b"".join(_bencode(v) for v in value) + b"e"
    elif isinstance(value, dict):
        items = sorted(value.items(), key=lambda x: x[0] if isinstance(x[0], (str, bytes)) else str(x[0]))
        encoded = b"d" + b"".join(
            _bencode(k if isinstance(k, (bytes, str)) else str(k)) +
            _bencode(v)
            for k, v in items
        ) + b"e"
    else:
        raise TypeError(f"Unsupported bencode type: {type(value)}")
    return encoded


def _create_torrent(data: bytes, name: str, piece_length: int = 16384) -> bytes:
    """Create a minimal single-file .torrent file (bencoded)."""
    pieces = b""
    for i in range(0, len(data), piece_length):
        piece = data[i:i + piece_length]
        pieces += hashlib.sha1(piece).digest()

    info = {
        "name": name,
        "length": len(data),
        "piece length": piece_length,
        "pieces": pieces,
    }
    torrent: dict = {"info": info}
    return _bencode(torrent)


# 兼容旧代码的默认目录常量（实际运行时使用临时目录）
TEST_DIR = Path(__file__).resolve().parent.parent / "server" / "test_files"

FILES = {
    "tiny_1kb.bin": 1 * 1024,
    "small_100kb.bin": 100 * 1024,
    "medium_1mb.bin": 1 * 1024 * 1024,
    "large_10mb.bin": 10 * 1024 * 1024,
    "huge_100mb.bin": 100 * 1024 * 1024,
}


METALINK_TEMPLATE = """<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="tiny_1kb.bin">
    <size>1024</size>
    <url priority="1">http://127.0.0.1:{port}/tiny_1kb.bin</url>
  </file>
</metalink>"""

METALINK_MEDIUM_TEMPLATE = """<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="medium_1mb.bin">
    <size>1048576</size>
    <url priority="1">http://127.0.0.1:{port}/medium_1mb.bin</url>
  </file>
</metalink>"""


def generate_test_files(directory: Path, port: int = 0) -> dict[str, dict[str, str | int]]:
    directory.mkdir(parents=True, exist_ok=True)
    manifest: dict[str, dict[str, str | int]] = {}

    for name, size in FILES.items():
        filepath = directory / name
        if filepath.exists() and filepath.stat().st_size == size:
            md5 = hashlib.md5()
            sha256 = hashlib.sha256()
            with open(filepath, "rb") as f:
                while chunk := f.read(65536):
                    md5.update(chunk)
                    sha256.update(chunk)
            manifest[name] = {"size": size, "md5": md5.hexdigest(), "sha256": sha256.hexdigest()}
            continue

        md5 = hashlib.md5()
        sha256 = hashlib.sha256()
        pattern = (name * 256)[:256].encode("utf-8")
        with open(filepath, "wb") as f:
            written = 0
            while written < size:
                chunk_size = min(len(pattern), size - written)
                chunk = pattern[:chunk_size]
                f.write(chunk)
                md5.update(chunk)
                sha256.update(chunk)
                written += chunk_size

        manifest[name] = {"size": size, "md5": md5.hexdigest(), "sha256": sha256.hexdigest()}

    manifest_path = directory / "manifest.json"
    with open(manifest_path, "w") as f:
        json.dump(manifest, f, indent=2)

    # Generate Metalink .meta4 files for protocol testing
    (directory / "test.meta4").write_text(METALINK_TEMPLATE.format(port=port), encoding="utf-8")
    (directory / "test_medium.meta4").write_text(METALINK_MEDIUM_TEMPLATE.format(port=port), encoding="utf-8")

    # Generate BitTorrent .torrent file for tiny_1kb.bin (used by Torrent downloader tests)
    tiny_path = directory / "tiny_1kb.bin"
    if tiny_path.exists():
        tiny_data = tiny_path.read_bytes()
        torrent_data = _create_torrent(tiny_data, "tiny_1kb.bin")
        (directory / "test_tiny.torrent").write_bytes(torrent_data)

    return manifest


def _resolve_file(root: Path, rel_path: str) -> Path | None:
    if not rel_path:
        return None
    filepath = root / rel_path
    if not filepath.exists() or not filepath.is_file():
        return None
    try:
        filepath.resolve().relative_to(root.resolve())
    except ValueError:
        return None
    return filepath


class _TestHTTPServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, addr: tuple[str, int], handler: type[BaseHTTPRequestHandler]):
        super().__init__(addr, handler)
        self.root_dir: Path = Path(".")
        self.manifest: dict[str, dict[str, str | int]] = {}
        self.request_log: list[dict[str, Any]] = []
        self.log_lock = threading.Lock()
        self.stop_event = threading.Event()
        self.flaky_counts: dict[str, int] = {}


class RangeRequestHandler(BaseHTTPRequestHandler):
    server: _TestHTTPServer

    def log_message(self, format: str, *args: tuple[Any]):
        pass

    def _record_request(self):
        record = {
            "method": self.command,
            "path": self.path,
            "headers": {k.lower(): v for k, v in self.headers.items()},
        }
        with self.server.log_lock:
            self.server.request_log.append(record)

    def _resolve_path(self, path: str | None = None):
        raw_path = path if path is not None else urlparse(self.path).path
        return _resolve_file(self.server.root_dir, raw_path.lstrip("/"))

    def _send_json(self, payload: dict | list, head_only: bool = False):
        data = json.dumps(payload).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if not head_only:
            self.wfile.write(data)

    def _send_xml(self, xml_text: str, head_only: bool = False):
        data = xml_text.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/metalink4+xml")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if not head_only:
            self.wfile.write(data)

    def _handle_meta4_special(self, path: str, head_only: bool) -> bool:
        port = self.server.server_address[1]
        if path == "/bad_meta4.meta4":
            # 镜像指向 404 文件，用于验证 Metalink 状态码校验
            xml = f"""<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="tiny_1kb.bin">
    <size>1024</size>
    <url priority="1">http://127.0.0.1:{port}/missing.bin</url>
  </file>
</metalink>"""
            self._send_xml(xml, head_only)
            return True
        if path == "/multi_meta4.meta4":
            sha = self.server.manifest.get("tiny_1kb.bin", {}).get("sha256")
            hash_xml = f'<hash type="sha-256">{sha}</hash>' if sha else ""
            xml = f"""<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="tiny_1kb.bin">
    <size>1024</size>
    {hash_xml}
    <url priority="1">http://127.0.0.1:{port}/missing.bin</url>
    <url priority="2">http://127.0.0.1:{port}/tiny_1kb.bin</url>
  </file>
</metalink>"""
            self._send_xml(xml, head_only)
            return True
        if path == "/badhash_meta4.meta4":
            xml = f"""<?xml version="1.0" encoding="UTF-8"?>
<metalink xmlns="urn:ietf:params:xml:ns:metalink">
  <file name="tiny_1kb.bin">
    <size>1024</size>
    <hash type="sha-256">{'0' * 64}</hash>
    <url priority="1">http://127.0.0.1:{port}/tiny_1kb.bin</url>
  </file>
</metalink>"""
            self._send_xml(xml, head_only)
            return True
        if path == "/meta4_404.meta4":
            self.send_error(404, "File not found")
            return True
        return False

    def _serve_file(self, filepath: Path, head_only: bool, ignore_range: bool = False, extra_headers: dict[str, str] | None = None):
        file_size = filepath.stat().st_size
        extra_headers = extra_headers or {}
        if head_only:
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(file_size))
            self.send_header("Accept-Ranges", "bytes")
            for k, v in extra_headers.items():
                self.send_header(k, v)
            self.end_headers()
            return

        range_header = None if ignore_range else self.headers.get("Range")
        if range_header:
            try:
                range_spec = range_header.replace("bytes=", "")
                start_str, end_str = range_spec.split("-")
                start = int(start_str)
                end = int(end_str) if end_str else file_size - 1
                end = min(end, file_size - 1)

                if start >= file_size or start > end:
                    self.send_error(416, "Range Not Satisfiable")
                    return

                content_length = end - start + 1
                self.send_response(206)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(content_length))
                self.send_header("Content-Range", f"bytes {start}-{end}/{file_size}")
                self.send_header("Accept-Ranges", "bytes")
                for k, v in extra_headers.items():
                    self.send_header(k, v)
                self.end_headers()

                with open(filepath, "rb") as f:
                    f.seek(start)
                    remaining = content_length
                    while remaining > 0:
                        chunk_size = min(65536, remaining)
                        chunk = f.read(chunk_size)
                        if not chunk:
                            break
                        self.wfile.write(chunk)
                        remaining -= len(chunk)
            except (ValueError, IndexError):
                self.send_error(400, "Bad Range header")
            return

        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(file_size))
        self.send_header("Accept-Ranges", "bytes")
        for k, v in extra_headers.items():
            self.send_header(k, v)
        self.end_headers()

        with open(filepath, "rb") as f:
            while True:
                chunk = f.read(65536)
                if not chunk:
                    break
                self.wfile.write(chunk)

    def _serve_stall(self, head_only: bool):
        if head_only:
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(1024 * 1024))
            self.end_headers()
            return
        try:
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(1024 * 1024))
            self.end_headers()
            self.wfile.write(b"\0" * 8192)
            self.wfile.flush()
            # 卡住不再发送数据，直到服务器停止或测试结束
            self.server.stop_event.wait(60)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_HEAD(self):
        self._record_request()
        path = urlparse(self.path).path
        if path in ("/empty", "/redirect-same", "/redirect-file", "/redirect-cross"):
            if path == "/empty":
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if path == "/redirect-same":
                self.send_response(302)
                self.send_header("Location", "/auth/tiny_1kb.bin")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if path == "/redirect-file":
                self.send_response(302)
                self.send_header("Location", "file:///etc/passwd")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            from urllib.parse import parse_qs
            ports = parse_qs(urlparse(self.path).query).get("port", [])
            try:
                target_port = int(ports[0])
                assert 0 < target_port < 65536
            except (IndexError, ValueError, AssertionError):
                self.send_error(400, "Bad port")
                return
            self.send_response(302)
            self.send_header("Location", f"http://127.0.0.1:{target_port}/file.bin")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self._handle_meta4_special(path, head_only=True):
            return
        if path == "/stall":
            self._serve_stall(head_only=True)
            return
        if path.startswith("/huge/"):
            # 声明超过安全上限的远端文件大小，用于验证程序在创建文件前拒绝超限文件
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str((1 << 50) + 1))
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            return
        if path.startswith("/oversize/"):
            # HEAD 声明 1024 字节，但 GET 实际返回 4096 字节
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", "1024")
            self.send_header("Accept-Ranges", "bytes")
            self.end_headers()
            return
        if path == "/slowheaders":
            self.server.stop_event.wait(30)
            return

        ignore_range = False
        extra_headers = None
        if path.startswith("/auth/"):
            if self.headers.get("X-Token") != "secret":
                self.send_error(403, "Forbidden")
                return
            path = path[len("/auth"):]
        elif path.startswith("/no-range/"):
            ignore_range = True
            path = path[len("/no-range"):]
        elif path.startswith("/flaky/"):
            path = path[len("/flaky"):]
        elif path.startswith("/h3fake/"):
            path = path[len("/h3fake"):]
            extra_headers = {"Alt-Svc": 'h3=":443"; ma=86400'}
        elif path == "/auth":
            if self.headers.get("X-Token") != "secret":
                self.send_error(403, "Forbidden")
                return
            path = "/tiny_1kb.bin"

        filepath = self._resolve_path(path)
        if filepath is None:
            self.send_error(404, "File not found")
            return
        self._serve_file(filepath, head_only=True, ignore_range=ignore_range, extra_headers=extra_headers)

    def do_GET(self):
        self._record_request()
        path = urlparse(self.path).path
        if path.startswith("/flaky/"):
            # 首次 GET 返回 500（用于重试测试），后续正常提供文件
            with self.server.log_lock:
                count = self.server.flaky_counts.get(path, 0) + 1
                self.server.flaky_counts[path] = count
            if count == 1:
                self.send_response(500)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            path = path[len("/flaky"):]
            filepath = self._resolve_path(path)
            if filepath is None:
                self.send_error(404, "File not found")
                return
            self._serve_file(filepath, head_only=False, ignore_range=False, extra_headers=None)
            return
        if path in ("/empty", "/redirect-same", "/redirect-file", "/redirect-cross"):
            if path == "/empty":
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if path == "/redirect-same":
                self.send_response(302)
                self.send_header("Location", "/auth/tiny_1kb.bin")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if path == "/redirect-file":
                self.send_response(302)
                self.send_header("Location", "file:///etc/passwd")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            from urllib.parse import parse_qs
            ports = parse_qs(urlparse(self.path).query).get("port", [])
            try:
                target_port = int(ports[0])
                assert 0 < target_port < 65536
            except (IndexError, ValueError, AssertionError):
                self.send_error(400, "Bad port")
                return
            self.send_response(302)
            self.send_header("Location", f"http://127.0.0.1:{target_port}/file.bin")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if path == "/manifest.json":
            self._send_json(self.server.manifest)
            return
        if self._handle_meta4_special(path, head_only=False):
            return
        if path == "/stall":
            self._serve_stall(head_only=False)
            return
        if path == "/slowheaders":
            self.server.stop_event.wait(30)
            return
        if path == "/huge_meta4.meta4":
            # 远大于 Metalink 描述文件上限的响应体，验证服务端不会无限读取
            size = 5 * 1024 * 1024
            self.send_response(200)
            self.send_header("Content-Type", "application/metalink4+xml")
            self.send_header("Content-Length", str(size))
            self.end_headers()
            chunk = b" " * 65536
            try:
                for _ in range(size // len(chunk)):
                    self.wfile.write(chunk)
            except (BrokenPipeError, ConnectionResetError):
                pass
            return
        if path.startswith("/huge/"):
            total = (1 << 50) + 1
            if self.headers.get("Range"):
                self.send_response(206)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", "1")
                self.send_header("Content-Range", f"bytes 0-0/{total}")
                self.end_headers()
                try:
                    self.wfile.write(b"\0")
                except (BrokenPipeError, ConnectionResetError):
                    pass
            else:
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(total))
                self.end_headers()
            return
        if path.startswith("/oversize/"):
            data = b"X" * 4096
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            try:
                self.wfile.write(data)
            except (BrokenPipeError, ConnectionResetError):
                pass
            return

        ignore_range = False
        extra_headers = None
        if path.startswith("/auth/"):
            if self.headers.get("X-Token") != "secret":
                self.send_error(403, "Forbidden")
                return
            path = path[len("/auth"):]
        elif path.startswith("/no-range/"):
            ignore_range = True
            path = path[len("/no-range"):]
        elif path.startswith("/h3fake/"):
            path = path[len("/h3fake"):]
            extra_headers = {"Alt-Svc": 'h3=":443"; ma=86400'}
        elif path == "/auth":
            if self.headers.get("X-Token") != "secret":
                self.send_error(403, "Forbidden")
                return
            path = "/tiny_1kb.bin"

        filepath = self._resolve_path(path)
        if filepath is None:
            self.send_error(404, "File not found")
            return

        self._serve_file(filepath, head_only=False, ignore_range=ignore_range, extra_headers=extra_headers)


class TestServer:
    """可被 pytest fixture 管理的测试服务器。"""
    __test__ = False  # 防止 pytest 将其识别为测试类

    def __init__(self, port: int | None = None):
        self._requested_port = 0 if port is None else port
        self.port = self._requested_port
        self._server: _TestHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self._manifest: dict[str, dict[str, str | int]] = {}
        self._temp_dir: Path | None = None

    @property
    def manifest(self) -> dict[str, dict[str, str | int]]:
        return self._manifest

    @property
    def request_log(self) -> list[dict[str, Any]]:
        return self._server.request_log if self._server else []

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self):
        self._temp_dir = Path(tempfile.mkdtemp(prefix="tld_test_files_"))
        # 先绑定端口以拿到实际端口（port=0 时由系统分配空闲端口）
        self._server = _TestHTTPServer(("127.0.0.1", self._requested_port), RangeRequestHandler)
        self.port = self._server.server_address[1]
        self._manifest = generate_test_files(self._temp_dir, self.port)
        self._server.root_dir = self._temp_dir
        self._server.manifest = self._manifest
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self):
        if self._server:
            self._server.stop_event.set()
            self._server.shutdown()
            self._server.server_close()
            self._server = None
        if self._temp_dir:
            shutil.rmtree(self._temp_dir, ignore_errors=True)
            self._temp_dir = None

    def url_for(self, filename: str) -> str:
        return f"{self.base_url}/{filename}"

    def manifest_for(self, filename: str) -> dict[str, str | int] | None:
        return self._manifest.get(filename)


def md5_file(filepath: str | Path) -> str:
    h = hashlib.md5()
    with open(filepath, "rb") as f:
        while chunk := f.read(8192):
            h.update(chunk)
    return h.hexdigest()


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]
