"""Test helpers: building archives with the ``corfs`` command (the Rust writer, used as
a black box), a model of the expected tree, a Range-capable HTTP server and a
request-counting source."""

from __future__ import annotations

import os
import random
import shutil
import subprocess
import threading
import zipfile
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

import corfs
from corfs import Entry, Kind

REPO = Path(__file__).resolve().parents[3]


def find_cli() -> str | None:
    env = os.environ.get("CORFS_CLI")
    if env:
        return env
    exe = "corfs.exe" if os.name == "nt" else "corfs"
    for profile in ("debug", "release"):
        p = REPO / "target" / profile / exe
        if p.is_file():
            return str(p)
    return shutil.which("corfs")


def cli() -> str:
    path = find_cli()
    if path is None:
        if os.environ.get("CORFS_REQUIRE_CLI"):
            pytest.fail("the corfs command was not found (build it with cargo build -p corfs-cli)")
        pytest.skip("the corfs command is not built (cargo build -p corfs-cli)")
    return path


def run_cli(*args: str | os.PathLike[str], cwd: Path | None = None) -> str:
    res = subprocess.run(
        [cli(), *map(str, args)], cwd=cwd, capture_output=True, text=True, encoding="utf-8"
    )
    if res.returncode != 0:
        raise AssertionError(f"corfs {args} failed: {res.stderr}")
    return res.stdout


# ---- the expected tree ---------------------------------------------------------------


@dataclass
class Tree:
    """Files (path -> bytes) and every directory (explicit and implied), root excluded."""

    files: dict[str, bytes] = field(default_factory=dict)
    dirs: set[str] = field(default_factory=set)

    def add_file(self, path: str, data: bytes) -> None:
        self.files[path] = data
        self._ancestors(path)

    def add_dir(self, path: str) -> None:
        self.dirs.add(path)
        self._ancestors(path)

    def _ancestors(self, path: str) -> None:
        parts = path.split("/")
        for k in range(1, len(parts)):
            self.dirs.add("/".join(parts[:k]))

    def subtree(self, top: str) -> Tree:
        """Everything at or below ``top`` (full paths kept)."""
        t = Tree()
        for p, d in self.files.items():
            if covers(top, p):
                t.add_file(p, d)
        for p in self.dirs:
            if covers(top, p):
                t.add_dir(p)
        return t

    def without(self, top: str) -> Tree:
        t = Tree()
        for p, d in self.files.items():
            if not covers(top, p):
                t.add_file(p, d)
        for p in self.dirs:
            if not covers(top, p):
                t.add_dir(p)
        return t

    def folded(self) -> Tree:
        """What a case-insensitive archive of this tree holds: every path lower-cased
        (ASCII only), the original spelling gone (``spec/format.md`` section 6.4)."""
        return Tree({fold(p): d for p, d in self.files.items()}, {fold(p) for p in self.dirs})

    def merged(self, other: Tree) -> Tree:
        t = Tree(dict(self.files), set(self.dirs))
        for p, d in other.files.items():
            t.add_file(p, d)
        for p in other.dirs:
            t.add_dir(p)
        return t


def covers(top: str, p: str) -> bool:
    return top == "" or p == top or p.startswith(top + "/")


def fold(s: str) -> str:
    """ASCII lower-casing, as the spec's ``fold`` (``str.lower`` would fold ``É`` too)."""
    return s.encode("utf-8").lower().decode("utf-8")  # bytes.lower() folds A-Z only


def parent_of(p: str) -> str:
    return p.rpartition("/")[0]


def expected_children(t: Tree, d: str) -> list[Entry]:
    """The listing of ``d``: files, then directories, each by the bytes of the name
    (``spec/format.md`` section 6.5)."""
    files = [p for p in t.files if parent_of(p) == d and p != d]
    dirs = [p for p in t.dirs if parent_of(p) == d and p != d]
    out = []

    def by_name(p: str) -> bytes:
        return p.rpartition("/")[2].encode("utf-8")

    for p in sorted(files, key=by_name):
        out.append(Entry(p.rpartition("/")[2], Kind.FILE, len(t.files[p])))
    for p in sorted(dirs, key=by_name):
        out.append(Entry(p.rpartition("/")[2], Kind.DIR, 0))
    return out


_NAME_CHARS = "abcxyzABCXYZ0189-_.~ 日本語éÉＡ🙂"


def random_name(rng: random.Random, n: int | None = None) -> str:
    while True:
        name = "".join(rng.choice(_NAME_CHARS) for _ in range(n or rng.randint(1, 10)))
        if name not in (".", "..") and not name.endswith((".zip", ".corfs")):
            return name


def random_tree(
    seed: int, *, files: int = 150, depth: int = 4, ci: bool = False, tops: int = 4
) -> Tree:
    """A random tree. Top-level names are plain ASCII (they become files and ZIP names
    on disk, see :func:`pack`); deeper names use any characters, including names that
    differ only in case (when ``ci`` is false; when it is true, names that fold to the
    same name cannot share a directory) and identical contents (for dedup)."""
    rng = random.Random(seed)
    t = Tree()
    contents = [rng.randbytes(rng.randint(0, 3000)) for _ in range(20)]
    budget = [files]

    def gen(prefix: str, level: int) -> None:
        used: set[str] = set()
        for _ in range(rng.randint(1, 9)):
            if budget[0] <= 0:
                return
            name = random_name(rng)
            key = fold(name) if ci else name
            if key in used:
                continue
            used.add(key)
            path = f"{prefix}/{name}"
            r = rng.random()
            if level < depth and r < 0.35:
                t.add_dir(path)
                gen(path, level + 1)
            elif r < 0.4:
                t.add_dir(path)  # stays empty
            else:
                budget[0] -= 1
                t.add_file(
                    path,
                    rng.choice(contents)
                    if rng.random() < 0.3
                    else rng.randbytes(rng.randint(0, 2000)),
                )

    for i in range(tops):
        top = f"d{i}"
        t.add_dir(top)
        gen(top, 1)
    t.add_file("top.txt", b"top level\n")
    t.add_file("empty.bin", b"")
    return t


def random_case(rng: random.Random, path: str) -> str:
    return "".join(c.swapcase() if c.isascii() and rng.random() < 0.5 else c for c in path)


# ---- building archives with the Rust writer ------------------------------------------


def write_source(t: Tree, src: Path) -> None:
    """Lay ``t`` out so that ``corfs pack --expand zip`` gives exactly ``t``: top-level
    files as files, each top-level directory as a ZIP of that name. ZIP names avoid the
    file system's limits on length, characters and case (macOS and Windows fold case)."""
    src.mkdir(parents=True)
    tops = {p.split("/")[0] for p in t.files} | {p.split("/")[0] for p in t.dirs}
    for top in sorted(tops):
        if top in t.files:
            (src / top).write_bytes(t.files[top])
            continue
        with zipfile.ZipFile(src / f"{top}.zip", "w", zipfile.ZIP_STORED) as z:
            for p in sorted(t.dirs):
                if p.startswith(top + "/"):
                    z.writestr(p[len(top) + 1 :] + "/", b"")
            for p, data in sorted(t.files.items()):
                if p.startswith(top + "/"):
                    z.writestr(p[len(top) + 1 :], data)


def pack(
    t: Tree,
    out: Path,
    *,
    dedup: str = "none",
    block_size: int | None = None,
    ignore_case: bool = False,
) -> Path:
    src = out.with_name(out.name + ".src")
    write_source(t, src)
    args: list[str | os.PathLike[str]] = ["pack", src, out, "--expand", "zip", "--dedup", dedup]
    if block_size is not None:
        args += ["--block-size", str(block_size)]
    if ignore_case:
        args.append("--ignore-case")
    run_cli(*args)
    shutil.rmtree(src)
    return out


# ---- HTTP ----------------------------------------------------------------------------


class _Server(ThreadingHTTPServer):
    # A deep listen queue: the default of 5 resets connections when the thread tests
    # connect all at once.
    request_queue_size = 128
    daemon_threads = True


class RangeServer:
    """A small HTTP server with Range support over files under ``root``, counting the
    requests per path and the connections. ``mode`` makes it misbehave for error tests.
    A path under ``/redirect/`` is redirected to the rest of it.

    ``etag``, when set, is sent with every response, and a Range request whose
    ``If-Match`` differs from it is refused with 412 (unless ``check_if_match`` is
    off, as on a server that ignores the header). ``if_match`` records the header of
    every request (``None`` when absent)."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.mode = "ok"
        self.etag: str | None = None
        self.check_if_match = True
        self.if_match: list[str | None] = []
        self.requests: list[str] = []
        self.connections = 0
        self.lock = threading.Lock()
        server = self

        class Handler(BaseHTTPRequestHandler):
            # Keep-alive, as the servers archives are read from (http.server's default
            # is HTTP/1.0, one connection per request).
            protocol_version = "HTTP/1.1"
            # The handler writes the head and the body separately; with Nagle's
            # algorithm the body then waits for the client's delayed ACK (40 ms on
            # Linux) on a kept connection. Servers set TCP_NODELAY for the same reason.
            disable_nagle_algorithm = True

            def log_message(self, *args: Any) -> None:
                pass

            def setup(self) -> None:
                super().setup()
                with server.lock:
                    server.connections += 1

            def do_GET(self) -> None:
                with server.lock:
                    server.requests.append(self.path)
                    server.if_match.append(self.headers.get("If-Match"))
                path = self.path.split("?", 1)[0]
                from urllib.parse import unquote

                if path.startswith("/redirect/"):
                    self.send_response(302)
                    self.send_header("Location", path.removeprefix("/redirect"))
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                f = server.root / unquote(path.lstrip("/"))
                if not f.is_file():
                    self.send_error(404)
                    return
                data = f.read_bytes()
                rng = self.headers.get("Range")
                if server.mode == "sleep":
                    import time

                    time.sleep(2)
                if rng is None or server.mode == "norange":
                    self.send_response(200)
                    self.send_etag()
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                tag = self.headers.get("If-Match")
                if tag is not None and server.check_if_match:
                    # Strong comparison (RFC 9110): a weak tag never matches.
                    current = server.etag
                    if current is None or current.startswith("W/") or tag != current:
                        self.send_response(412)
                        self.send_header("Content-Length", "0")
                        self.end_headers()
                        return
                a, _, b = rng.removeprefix("bytes=").partition("-")
                start = int(a)
                end = min(int(b) if b else len(data) - 1, len(data) - 1)
                if start >= len(data):
                    self.send_response(416)
                    self.send_header("Content-Range", f"bytes */{len(data)}")
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                body = data[start : end + 1]
                cr = f"bytes {start}-{end}/{len(data)}"
                if server.mode == "short":
                    body = body[:-1]
                elif server.mode == "wrongrange":
                    cr = f"bytes {start + 1}-{end + 1}/{len(data)}"
                elif server.mode == "changed":
                    cr = f"bytes {start}-{end}/{len(data) + server.requests.__len__()}"
                self.send_response(206)
                self.send_etag()
                self.send_header("Content-Range", cr)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                if server.mode == "drop":
                    # Closes the connection without saying so, as a server does with an
                    # idle connection after its keep-alive timeout.
                    self.close_connection = True

            def send_etag(self) -> None:
                if server.etag is not None:
                    self.send_header("ETag", server.etag)

        self.httpd = _Server(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def url(self, path: Path) -> str:
        from urllib.parse import quote

        rel = path.resolve().relative_to(self.root.resolve()).as_posix()
        return f"http://127.0.0.1:{self.httpd.server_address[1]}/{quote(rel)}"

    def count(self) -> int:
        with self.lock:
            return len(self.requests)

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()


@contextmanager
def range_server(root: Path) -> Iterator[RangeServer]:
    s = RangeServer(root)
    try:
        yield s
    finally:
        s.close()


class CountingSource:
    """Wraps a source and counts reads (each one a request for a remote store)."""

    def __init__(self, inner: corfs.RangeSource, log: list[tuple[int, int]] | None = None) -> None:
        self.inner = inner
        self.log: list[tuple[int, int]] = [] if log is None else log

    def read_range(self, offset: int, length: int) -> bytes:
        self.log.append((offset, length))
        return self.inner.read_range(offset, length)

    def read_head(self, length: int) -> bytes:
        self.log.append((0, length))
        return self.inner.read_head(length)

    def size(self) -> int | None:
        return self.inner.size()

    def close(self) -> None:
        close = getattr(self.inner, "close", None)
        if close is not None:
            close()


class BytesSource:
    """An archive in memory."""

    def __init__(self, data: bytes, known_size: bool = True) -> None:
        self.data = data
        self.known = known_size

    def read_range(self, offset: int, length: int) -> bytes:
        out = self.data[offset : offset + length]
        if len(out) != length:
            raise corfs.CorfsIOError("short read")
        return out

    def read_head(self, length: int) -> bytes:
        return self.data[:length]

    def size(self) -> int | None:
        return len(self.data) if self.known else None
