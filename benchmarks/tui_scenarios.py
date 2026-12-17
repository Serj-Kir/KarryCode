"""Deterministic real-terminal TUI scenarios and latency/stability checks for KarryCode."""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import random
import re
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from queue import Empty, Queue
from urllib.parse import urlsplit

import psutil
import pyte

if sys.platform == "win32":
    from winpty import PtyProcess
else:
    import fcntl
    import pty
    import select
    import struct
    import termios

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

if sys.platform == "win32":
    import windows_cli  # noqa: E402
else:
    windows_cli = None  # type: ignore[assignment]

MODEL = "fixture"
PROMPT = "Summarize the benchmark fixture using plain text. Do not use tools or change files."
END = "BENCHMARK COMPLETE"
LINES = [f"Benchmark line {i:03}: The terminal renders this fixed text reply.\n" for i in range(100)]
READY_RE = r"Ready\. /help|Готов\. /help|Write a message|Напиши сообщение"
MIB = 2**20


def expected_picker_items(rows: int) -> int:
    if rows > 30:
        return min(16, 4 + ((rows - 30 + 1) // 2))
    if rows >= 20:
        return 4
    if rows >= 17:
        return 3
    return 2


def check(result: dict) -> None:
    rows = result["rows"]
    n = expected_picker_items(rows)
    assert result["modal_errors"] == [], f"modal_errors={result['modal_errors']!r}"
    assert result["sent_requests"] == 0, f"sent_requests={result['sent_requests']}"
    assert result["visible_items"] == [n, n], (
        f"rows={rows}: expected [{n}, {n}], got {result['visible_items']}"
    )
    assert result["draft_after"] == "япроверка", f"draft_after={result['draft_after']!r}"
    assert result["history_shift"] == 0, f"history_shift={result['history_shift']}"


class ScenarioTerminal:
    """Cross-platform PTY + pyte terminal driver (ConPTY on Windows, stdlib pty on Linux)."""

    def __init__(self, command: list[str], cwd: Path, env: dict[str, str], size: tuple[int, int]):
        cols, rows = size
        self.cols = cols
        self.rows = rows
        self.started = time.perf_counter()
        self.screen = pyte.Screen(cols, rows)
        self.parser = pyte.Stream(self.screen)
        self.output: Queue[str] = Queue()
        self._closed = False
        if sys.platform == "win32":
            self._win = PtyProcess.spawn(command, cwd=str(cwd), env=env, dimensions=(rows, cols))
            self.pid = self._win.pid
            self._linux_fd = None
            self._linux_proc = None
        else:
            master, slave = pty.openpty()
            winsize = struct.pack("HHHH", rows, cols, 0, 0)
            fcntl.ioctl(slave, termios.TIOCSWINSZ, winsize)
            self._linux_proc = subprocess.Popen(
                command,
                cwd=str(cwd),
                env=env,
                stdin=slave,
                stdout=slave,
                stderr=slave,
                close_fds=True,
                start_new_session=True,
            )
            os.close(slave)
            self._linux_fd = master
            self._win = None
            self.pid = self._linux_proc.pid
        self.proc = psutil.Process(self.pid)
        threading.Thread(target=self._collect, daemon=True).start()

    def isalive(self) -> bool:
        if self._win is not None:
            return self._win.isalive()
        assert self._linux_proc is not None
        return self._linux_proc.poll() is None

    def _collect(self) -> None:
        if self._win is not None:
            while self._win.isalive():
                try:
                    data = self._win.read(65536)
                    if data:
                        self.output.put(data)
                except (EOFError, OSError):
                    break
        else:
            assert self._linux_fd is not None
            while not self._closed:
                rlist, _, _ = select.select([self._linux_fd], [], [], 0.1)
                if not rlist:
                    if not self.isalive():
                        break
                    continue
                try:
                    raw = os.read(self._linux_fd, 65536)
                    if not raw:
                        break
                    self.output.put(raw.decode("utf-8", errors="replace"))
                except OSError:
                    break

    def display(self) -> str:
        while True:
            try:
                self.parser.feed(self.output.get_nowait())
            except Empty:
                return "\n".join(self.screen.display)

    def lines(self) -> list[str]:
        self.display()
        return list(self.screen.display)

    def wait(self, pattern: str, seconds: float = 20.0) -> str:
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            frame = self.display()
            if re.search(pattern, frame, re.I):
                return frame
            if not self.isalive() and self.output.empty():
                break
            time.sleep(0.03)
        raise RuntimeError(f"Expected {pattern!r}\n{self.display()}")

    def write(self, data: str) -> None:
        if self._win is not None:
            self._win.write(data)
        else:
            assert self._linux_fd is not None
            os.write(self._linux_fd, data.encode("utf-8"))

    def resize(self, cols: int, rows: int) -> None:
        self.cols = cols
        self.rows = rows
        if self._win is not None:
            self._win.setwinsize(rows, cols)
        else:
            assert self._linux_fd is not None
            winsize = struct.pack("HHHH", rows, cols, 0, 0)
            fcntl.ioctl(self._linux_fd, termios.TIOCSWINSZ, winsize)
        self.screen.resize(rows, cols)

    def exit_cleanly(self, timeout: float = 6.0) -> bool:
        self.write("\x1b\x1b")
        time.sleep(0.08)
        self.write("\x15/exit\r")
        until = time.monotonic() + timeout
        while self.isalive() and time.monotonic() < until:
            self.display()
            time.sleep(0.05)
        return not self.isalive()

    def rss_mib(self) -> float:
        rss = 0
        for p in [self.proc, *self.proc.children(recursive=True)]:
            with contextlib.suppress(psutil.NoSuchProcess, psutil.AccessDenied):
                rss += p.memory_info().rss
        return round(rss / MIB, 2)

    def handles_and_children(self) -> tuple[int, int]:
        children = 0
        handles = 0
        with contextlib.suppress(psutil.NoSuchProcess, psutil.AccessDenied):
            children = len(self.proc.children(recursive=True))
            if hasattr(self.proc, "num_handles"):
                handles = int(self.proc.num_handles())
            elif hasattr(self.proc, "num_fds"):
                handles = int(self.proc.num_fds())
        return handles, children

    def close(self) -> None:
        self._closed = True
        children = []
        with contextlib.suppress(psutil.NoSuchProcess):
            children = self.proc.children(recursive=True)
        if self._win is not None:
            if self._win.isalive():
                with contextlib.suppress(Exception):
                    self._win.terminate(force=True)
        elif self._linux_proc is not None:
            if self._linux_proc.poll() is None:
                with contextlib.suppress(Exception):
                    self._linux_proc.terminate()
                    self._linux_proc.wait(timeout=2)
            if self._linux_fd is not None:
                with contextlib.suppress(OSError):
                    os.close(self._linux_fd)
        for child in children:
            with contextlib.suppress(psutil.NoSuchProcess, psutil.AccessDenied):
                child.terminate()


class ScenarioServer(ThreadingHTTPServer):
    allow_reuse_address = True

    def __init__(self, mode: str = "normal", stream_delay: float = 0.03):
        super().__init__(("127.0.0.1", 0), ScenarioHandler)
        self.mode = mode
        self.stream_delay = stream_delay
        self.requests: list[dict] = []
        self.scripted_replies: list[str] = []
        self.on_reply_sent = None


class ScenarioHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def _json(self, status: int, payload: dict) -> None:
        data = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        if urlsplit(self.path).path == "/v1/models":
            self._json(
                200,
                {"data": [{"id": MODEL, "context_length": 32768, "max_output_tokens": 4096}]},
            )
        else:
            self.send_error(404)

    def do_POST(self) -> None:
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length)) if length else {}
        path = urlsplit(self.path).path
        srv: ScenarioServer = self.server  # type: ignore[assignment]
        srv.requests.append({"path": path, "model": body.get("model"), "stream": body.get("stream")})

        if srv.mode == "http_401":
            self._json(401, {"error": {"message": "Invalid API key"}})
            return
        if srv.mode == "http_429":
            self._json(429, {"error": {"message": "Rate limit exceeded"}})
            return
        if srv.mode == "http_400":
            self._json(400, {"error": {"message": "Unsupported model requested"}})
            return

        if srv.scripted_replies:
            reply_text = srv.scripted_replies.pop(0)
            if srv.on_reply_sent:
                srv.on_reply_sent(reply_text)
            chunks = [reply_text]
            delay = 0.0
        else:
            messages = body.get("messages", [])
            last = json.dumps(messages[-1]["content"]) if messages else ""
            if PROMPT in last:
                chunks = [*LINES, END]
                delay = srv.stream_delay
            elif "summarize" in last.lower() or "сводк" in last.lower():
                chunks = ["Compacted summary of earlier conversation."]
                delay = 0.0
            else:
                chunks = ["Fixture OK response."]
                delay = 0.0

        model = body.get("model", MODEL)
        if not body.get("stream"):
            self._json(
                200,
                {
                    "id": "chatcmpl-fixture",
                    "object": "chat.completion",
                    "created": 1700000000,
                    "model": model,
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": "".join(chunks)},
                            "finish_reason": "stop",
                        }
                    ],
                },
            )
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        try:
            self._chunk(model, {"role": "assistant"})
            for piece in chunks:
                if delay > 0:
                    time.sleep(delay)
                self._chunk(model, {"content": piece})
            self._chunk(model, {}, "stop")
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def _chunk(self, model: str, delta: dict, finish: str | None = None) -> None:
        event = {
            "id": "chatcmpl-fixture",
            "object": "chat.completion.chunk",
            "created": 1700000000,
            "model": model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }
        self.wfile.write(f"data: {json.dumps(event)}\n\n".encode("utf-8"))
        self.wfile.flush()


def isolated_env(temp_dir: Path, endpoint: str | None = None) -> dict[str, str]:
    if windows_cli is not None:
        env = windows_cli.isolated_environment(temp_dir, endpoint or "http://127.0.0.1:1")
        if endpoint is None:
            for k in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
                env.pop(k, None)
        return env
    env = {
        k: v
        for k, v in os.environ.items()
        if k in {"PATH", "HOME", "LANG", "LC_ALL", "TERM", "USER", "SHELL"}
    }
    for key in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "TMPDIR"):
        p = temp_dir / key.lower()
        p.mkdir(exist_ok=True)
        env[key] = str(p)
    env.update(TERM="xterm-256color", COLORTERM="truecolor", NO_PROXY="localhost,127.0.0.1")
    return env


def seed_profile(exe: Path, temp_dir: Path, endpoint: str, size: tuple[int, int] = (120, 30)) -> tuple[Path, dict[str, str]]:
    workspace = temp_dir / "project"
    workspace.mkdir(exist_ok=True)
    (workspace / "sample.txt").write_text("alpha\nbeta\ngamma\n", encoding="utf-8")
    env = isolated_env(temp_dir, endpoint)
    term = ScenarioTerminal([str(exe)], workspace, env, size)
    try:
        term.wait(r"First launch|Первый запуск")
        term.write("\x1b[B\x1b[B\r")
        term.wait("2/3")
        term.write(f"{endpoint}/v1\tfixture-key\r")
        term.wait("3/3")
        term.write("\r")
        term.wait(r"fixture")
        term.write("\r")
        term.wait(r"New model|Новая модель")
        term.write("\r")
        term.wait(r"Save your setup|Сохранить настройку")
        term.write("\r")
        term.wait(READY_RE)
        assert term.exit_cleanly(), f"seed failed to exit cleanly:\n{term.display()}"
    finally:
        term.close()
    return workspace, env


def exe_version(exe: Path) -> str:
    out = subprocess.check_output([str(exe), "--version"], text=True, stderr=subprocess.STDOUT, timeout=10)
    return out.strip()


def count_picker_rows(lines: list[str]) -> int:
    # Command picker rows render below the composer bottom border (╰...╯) and contain `/<cmd>`.
    bottom_border = -1
    for i, line in enumerate(lines):
        if "╰" in line and "╯" in line:
            bottom_border = i
    if bottom_border < 0:
        return 0
    count = 0
    for line in lines[bottom_border + 1 :]:
        # Stop at footer hints row (`Ctrl+P` / `/ Commands` / `Alt+S` / `F4` / `ctx`)
        if re.search(
            r"(Alt\+S|F4)\s+(Overview|Feed|Обзор|Лента)|(Alt\+A|F6)\s+(Access|Доступ)|ctx\s+\d+%",
            line,
        ):
            break
        if re.search(r"(?:^|\s)/[a-z]+", line):
            count += 1
    return count


def extract_composer_draft(lines: list[str]) -> str:
    top_border = -1
    bottom_border = -1
    for i, line in enumerate(lines):
        if "╭" in line and "╮" in line:
            top_border = i
        elif "╰" in line and "╯" in line and top_border >= 0:
            bottom_border = i
    if top_border < 0 or bottom_border <= top_border:
        return ""
    body_parts = []
    for line in lines[top_border + 1 : bottom_border]:
        if "───" in line:
            break
        if "│" in line:
            inner = line.split("│", 1)[1]
            if "│" in inner:
                inner = inner.rsplit("│", 1)[0]
            # Strip leading `+ ` button and trailing `↵` submit glyph and caret bars
            inner = re.sub(r"^\s*\+\s*", "", inner)
            inner = inner.replace("↵", "").replace("│", "").replace("▏", "").replace("|", "").strip()
            if inner:
                body_parts.append(inner)
    return "".join(body_parts)


def run_picker_case(exe: Path, size: tuple[int, int]) -> dict:
    cols, rows = size
    t0 = time.perf_counter()
    with ScenarioServer() as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{srv.server_port}"
        with tempfile.TemporaryDirectory(prefix="kc-picker-", ignore_cleanup_errors=True) as td:
            temp_dir = Path(td)
            # Seed at comfortable 120x30 first so narrow 40x14 opens straight into the TUI
            workspace, env = seed_profile(exe, temp_dir, endpoint, size=(120, 30))
            srv.requests.clear()
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                time.sleep(0.08)
                before_lines = term.lines()
                rail_present = any("Workspace" in ln or "Проект" in ln for ln in before_lines[:6])
                hist_cols = cols - 30 if cols >= 100 else cols
                history_before = [ln[:hist_cols] for ln in before_lines[1:4]]

                term.write("проверка")
                time.sleep(0.15)
                term.write("\x1b[H")  # Home
                time.sleep(0.08)
                term.write("\x10")  # Ctrl+P
                time.sleep(0.2)
                picker_top_lines = term.lines()
                top_count = count_picker_rows(picker_top_lines)

                for _ in range(40):
                    term.write("\x1b[B")
                time.sleep(0.2)
                picker_bot_lines = term.lines()
                bot_count = count_picker_rows(picker_bot_lines)

                term.write("\x1b")  # Esc closes picker
                time.sleep(0.12)
                term.write("я")
                time.sleep(0.18)
                after_lines = term.lines()
                draft_after = extract_composer_draft(after_lines)
                history_after = [ln[:hist_cols] for ln in after_lines[1:4]]
                history_shift = 0 if history_before == history_after else 1

                modal_errors = []
                frame_text = "\n".join(after_lines)
                for err_pat in ("Unknown command", "Неизвестная команда", "panicked at"):
                    if err_pat in frame_text:
                        modal_errors.append(err_pat)

                clean_exit = term.exit_cleanly()
                if not clean_exit:
                    modal_errors.append("did_not_exit_cleanly")
            finally:
                term.close()
        srv.shutdown()
    return {
        "version": exe_version(exe),
        "case": "picker",
        "size": [cols, rows],
        "cols": cols,
        "rows": rows,
        "lang": "en/ru",
        "actions": 45,
        "duration_s": round(time.perf_counter() - t0, 3),
        "modal_errors": modal_errors,
        "sent_requests": len(srv.requests),
        "visible_items": [top_count, bot_count],
        "draft_after": draft_after,
        "history_shift": history_shift,
        "rail_visible": rail_present,
        "picker_frame": "\n".join(picker_top_lines),
    }


def run_stream_latency_case(exe: Path, size: tuple[int, int]) -> dict:
    cols, rows = size
    t0 = time.perf_counter()
    latencies_ms: list[float] = []
    with ScenarioServer(stream_delay=0.05) as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{srv.server_port}"
        with tempfile.TemporaryDirectory(prefix="kc-stream-", ignore_cleanup_errors=True) as td:
            workspace, env = seed_profile(exe, Path(td), endpoint)
            srv.requests.clear()
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                term.write(PROMPT + "\r")
                term.wait(r"Benchmark line 001", seconds=10.0)
                typed = ""
                alphabet = "abcdefghij"
                for i in range(100):
                    ch = alphabet[i % len(alphabet)]
                    typed += ch
                    # Use a unique 3-char suffix probe after clearing periodically so composer stays 1 line
                    if len(typed) > 20:
                        term.write("\x15")
                        clr_deadline = time.perf_counter() + 0.3
                        while time.perf_counter() < clr_deadline:
                            d = extract_composer_draft(term.lines())
                            if d == "" or "Write a message" in d or "Напиши сообщение" in d:
                                break
                            time.sleep(0.002)
                        typed = ch
                    sent_at = time.perf_counter()
                    term.write(ch)
                    deadline = sent_at + 0.5
                    seen = False
                    while time.perf_counter() < deadline:
                        draft = extract_composer_draft(term.lines())
                        if draft.endswith(typed):
                            latencies_ms.append((time.perf_counter() - sent_at) * 1000.0)
                            seen = True
                            break
                        time.sleep(0.002)
                    if not seen:
                        latencies_ms.append(500.0)
                term.wait(END, seconds=20.0)
                term.write("\x15")
                time.sleep(0.05)
                clean_exit = term.exit_cleanly()
            finally:
                term.close()
        srv.shutdown()
    ordered = sorted(latencies_ms)
    p95_idx = min(len(ordered) - 1, int(0.95 * len(ordered)))
    return {
        "version": exe_version(exe),
        "case": "stream_latency",
        "size": [cols, rows],
        "samples": len(ordered),
        "median_ms": round(statistics.median(ordered), 2) if ordered else 0.0,
        "p95_ms": round(ordered[p95_idx], 2) if ordered else 0.0,
        "max_ms": round(max(ordered), 2) if ordered else 0.0,
        "clean_exit": clean_exit,
        "duration_s": round(time.perf_counter() - t0, 3),
    }


def run_resize_mouse_case(exe: Path, size: tuple[int, int]) -> dict:
    cols, rows = size
    t0 = time.perf_counter()
    with ScenarioServer() as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{srv.server_port}"
        with tempfile.TemporaryDirectory(prefix="kc-resize-", ignore_cleanup_errors=True) as td:
            workspace, env = seed_profile(exe, Path(td), endpoint)
            srv.requests.clear()
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                term.write("draft_keep")
                time.sleep(0.1)
                # Hold left mouse button down, resize terminal while held, release mouse
                term.write("\x1b[<0;12;28M")
                time.sleep(0.05)
                term.resize(96, 24)
                time.sleep(0.1)
                term.write("\x1b[<0;12;28m")
                time.sleep(0.1)
                term.resize(cols, rows)
                time.sleep(0.15)
                draft = extract_composer_draft(term.lines())
                clean_exit = term.exit_cleanly()
            finally:
                term.close()
        srv.shutdown()
    assert draft == "draft_keep", f"draft corrupted after mouse-hold resize: {draft!r}"
    assert clean_exit, "failed to exit cleanly after resize during mouse hold"
    return {
        "version": exe_version(exe),
        "case": "resize_mouse",
        "size": [cols, rows],
        "draft_preserved": draft == "draft_keep",
        "sent_requests": len(srv.requests),
        "clean_exit": clean_exit,
        "duration_s": round(time.perf_counter() - t0, 3),
    }


def run_fuzz_2200_case(exe: Path, size: tuple[int, int]) -> dict:
    cols, rows = size
    t0 = time.perf_counter()
    rng = random.Random(20261213)
    tokens = [
        "a", "b", "я", "ж", " ", "\x1b[D", "\x1b[C", "\x1b[H", "\x1b[F", "\x7f",
        "\x10", "\x1b", "\x1bOQ", "\x1bOS", "\x1b[5~", "\x1b[6~", "\x15",
        "\x1b[<35;10;10M", "\x1b[<64;20;10M", "\x1b[<65;20;10M",
    ]
    with ScenarioServer() as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{srv.server_port}"
        with tempfile.TemporaryDirectory(prefix="kc-fuzz-", ignore_cleanup_errors=True) as td:
            workspace, env = seed_profile(exe, Path(td), endpoint)
            srv.requests.clear()
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                batch = []
                for idx in range(2200):
                    if idx in (500, 1100, 1700):
                        if batch:
                            term.write("".join(batch))
                            batch.clear()
                        term.display()
                        term.resize(98 if idx == 1100 else cols, 24 if idx == 1100 else rows)
                        continue
                    batch.append(rng.choice(tokens))
                    if len(batch) >= 25:
                        term.write("".join(batch))
                        batch.clear()
                        time.sleep(0.004)
                        term.display()
                if batch:
                    term.write("".join(batch))
                time.sleep(0.25)
                frame = term.display()
                assert term.isalive(), "process died during 2200-event fuzz sequence"
                assert "panicked at" not in frame, "panic detected during fuzz"
                # Ensure exit remains reachable after arbitrary fuzz state
                term.write("\x1b\x1b\x15")
                time.sleep(0.1)
                clean_exit = term.exit_cleanly()
                assert clean_exit, f"exit unreachable after fuzz:\n{term.display()}"
            finally:
                term.close()
        srv.shutdown()
    return {
        "version": exe_version(exe),
        "case": "fuzz_2200",
        "size": [cols, rows],
        "events": 2200,
        "sent_requests": len(srv.requests),
        "clean_exit": clean_exit,
        "duration_s": round(time.perf_counter() - t0, 3),
    }


def run_errors_and_modes_case(exe: Path, size: tuple[int, int]) -> dict:
    cols, rows = size
    t0 = time.perf_counter()
    checks: dict[str, bool] = {}

    with tempfile.TemporaryDirectory(prefix="kc-modes-", ignore_cleanup_errors=True) as td:
        temp_dir = Path(td)
        with ScenarioServer(mode="normal") as srv:
            threading.Thread(target=srv.serve_forever, daemon=True).start()
            endpoint = f"http://127.0.0.1:{srv.server_port}"
            workspace, env = seed_profile(exe, temp_dir, endpoint)

            # 1. HTTP 401, 429, 400 error handling without losing session/profile
            for err_mode, expected_code in [("http_401", "401"), ("http_429", "429"), ("http_400", "400")]:
                srv.mode = err_mode
                term = ScenarioTerminal([str(exe)], workspace, env, size=size)
                try:
                    term.wait(READY_RE)
                    term.write("hello error check\r")
                    frame = term.wait(expected_code, seconds=10.0)
                    checks[err_mode] = expected_code in frame and term.exit_cleanly()
                finally:
                    term.close()

            # 2. Normal mode: /temporary + /compact
            srv.mode = "normal"
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                term.write("/temporary\r")
                frame = term.wait(r"Temporary chat|Временный чат", seconds=8.0)
                checks["temporary"] = bool(re.search(r"Temporary chat|Временный чат", frame, re.I))
                term.write("/compact\r")
                time.sleep(0.3)
                checks["compact_safe"] = term.isalive() and term.exit_cleanly()
            finally:
                term.close()

            # 3. Headless `-p -` piped stdin: stdout must contain ONLY clean final reply, exit 0
            proc = subprocess.run(
                [str(exe), str(workspace), "-p", "-"],
                input="Reply briefly\n",
                text=True,
                capture_output=True,
                env=env,
                timeout=20,
            )
            checks["headless_stdin"] = (
                proc.returncode == 0
                and "Fixture OK response." in proc.stdout
                and "\x1b[" not in proc.stdout
            )
            srv.shutdown()

        # 4. Network error (server now shut down -> connection refused)
        term = ScenarioTerminal([str(exe)], workspace, env, size=size)
        try:
            term.wait(READY_RE)
            term.write("network down check\r")
            frame = term.wait(r"connection failed|Не удалось подключиться", seconds=12.0)
            checks["network_down"] = bool(frame) and term.exit_cleanly()
        finally:
            term.close()

        # 5. `--safe` and `--safe-ui`
        for flag in ("--safe", "--safe-ui"):
            term = ScenarioTerminal([str(exe), flag], workspace, env, size=size)
            try:
                term.wait(r"Recovery|Безопасный|Ready\. /help|Готов\. /help|Write a message")
                checks[flag] = term.exit_cleanly()
            finally:
                term.close()

    assert all(checks.values()), f"errors_and_modes failures: {checks}"
    return {
        "version": exe_version(exe),
        "case": "errors_and_modes",
        "size": [cols, rows],
        "checks": checks,
        "duration_s": round(time.perf_counter() - t0, 3),
    }


def run_tabs_leak_case(exe: Path, size: tuple[int, int]) -> dict:
    cols, rows = size
    t0 = time.perf_counter()
    with ScenarioServer() as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{srv.server_port}"
        with tempfile.TemporaryDirectory(prefix="kc-tabs-", ignore_cleanup_errors=True) as td:
            workspace, env = seed_profile(exe, Path(td), endpoint)
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                rss_start = term.rss_mib()
                handles_start, children_start = term.handles_and_children()
                rss_cycle1 = rss_start
                handles_cycle1 = handles_start
                for cycle in range(20):
                    # Open 9 additional tabs (total 10), then close all 9
                    for _ in range(9):
                        term.write("\x14")  # Ctrl+T
                        time.sleep(0.015)
                    term.display()
                    for _ in range(9):
                        term.write("\x17")  # Ctrl+W
                        time.sleep(0.015)
                    term.display()
                    if cycle == 0:
                        rss_cycle1 = term.rss_mib()
                        handles_cycle1, _ = term.handles_and_children()
                time.sleep(0.2)
                rss_end = term.rss_mib()
                handles_end, children_end = term.handles_and_children()
                clean_exit = term.exit_cleanly()
            finally:
                term.close()
        srv.shutdown()
    assert clean_exit, "tabs_leak failed clean exit"
    return {
        "version": exe_version(exe),
        "case": "tabs_leak",
        "size": [cols, rows],
        "cycles": 20,
        "tabs_per_cycle": 10,
        "rss_start_mib": rss_start,
        "rss_cycle1_mib": rss_cycle1,
        "rss_end_mib": rss_end,
        "rss_delta_mib": round(rss_end - rss_cycle1, 2),
        "handles_start": handles_start,
        "handles_cycle1": handles_cycle1,
        "handles_end": handles_end,
        "children_start": children_start,
        "children_end": children_end,
        "clean_exit": clean_exit,
        "duration_s": round(time.perf_counter() - t0, 3),
    }


def run_captures_case(exe: Path, size: tuple[int, int]) -> dict:
    """Captures all 6 real TUI frames: Overview, Feed, Commands, Details, Questions, Conflict."""
    cols, rows = size
    t0 = time.perf_counter()
    frames: dict[str, str] = {}
    with ScenarioServer(stream_delay=0.0) as srv:
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        endpoint = f"http://127.0.0.1:{srv.server_port}"
        with tempfile.TemporaryDirectory(prefix="kc-cap-", ignore_cleanup_errors=True) as td:
            workspace, env = seed_profile(exe, Path(td), endpoint)
            target_file = workspace / "sample.txt"

            # 1. Overview + Commands + Feed + Details
            srv.scripted_replies = [
                json.dumps({"action": "read", "path": "sample.txt"}),
                "Read sample.txt and verified alpha/beta/gamma.",
            ]
            term = ScenarioTerminal([str(exe)], workspace, env, size=size)
            try:
                term.wait(READY_RE)
                frames["overview"] = term.display()

                # Commands frame
                term.write("\x10")
                time.sleep(0.2)
                frames["commands"] = term.display()
                term.write("\x1b")
                time.sleep(0.1)

                # Turn with read tool -> capture Details (F2) and Feed (F4 hides Overview)
                term.write("inspect sample.txt\r")
                term.wait(r"verified alpha/beta/gamma", seconds=12.0)
                term.write("\x1bOQ")  # F2 Details
                time.sleep(0.2)
                frames["details"] = term.display()
                term.write("\x1bOS")  # F4 toggle Overview off -> Feed
                time.sleep(0.2)
                frames["feed"] = term.display()
                term.write("\x1bOS")  # restore Overview
                time.sleep(0.1)

                # 2. Questions frame
                srv.scripted_replies = [
                    json.dumps(
                        {
                            "action": "ask_user",
                            "questions": [
                                {
                                    "id": "target",
                                    "title": "Output format",
                                    "text": "Choose output format?",
                                    "options": [
                                        {"label": "JSON", "description": "Machine readable"},
                                        {"label": "Markdown", "description": "Human readable"},
                                    ],
                                }
                            ],
                        }
                    ),
                    "Using JSON format.",
                ]
                term.write("ask me format\r")
                term.wait(r"Choose output format", seconds=10.0)
                frames["questions"] = term.display()
                term.write("\r")  # select first option
                time.sleep(0.15)
                term.write("\r")  # confirm
                term.wait(r"Using JSON format", seconds=10.0)

                # 3. Conflict frame: model reads sample.txt, external write mutates it before edit!
                def mutate_before_edit(reply_text: str) -> None:
                    if '"action": "edit"' in reply_text:
                        target_file.write_text("alpha-EXTERNAL\nbeta\ngamma\n", encoding="utf-8")

                srv.on_reply_sent = mutate_before_edit
                srv.scripted_replies = [
                    json.dumps({"action": "read", "path": "sample.txt"}),
                    json.dumps(
                        {
                            "action": "edit",
                            "edit": {
                                "path": "sample.txt",
                                "before": "beta",
                                "after": "BETA-PROPOSED",
                                "reason": "Update beta",
                            },
                        }
                    ),
                    "Conflict noted.",
                ]
                term.write("update beta\r")
                term.wait(r"Version conflict|Конфликт версий", seconds=12.0)
                frames["conflict"] = term.display()
                term.write("\x1b")  # Esc stops the conflict turn cleanly
                term.wait(r"Step stopped|Шаг остановлен|Conflict noted|canceled|отмен", seconds=10.0)
                assert term.exit_cleanly()
            finally:
                term.close()
        srv.shutdown()
    assert set(frames.keys()) == {"overview", "feed", "commands", "details", "questions", "conflict"}
    return {
        "version": exe_version(exe),
        "case": "captures",
        "size": [cols, rows],
        "captured": sorted(frames.keys()),
        "frames": frames,
        "duration_s": round(time.perf_counter() - t0, 3),
    }


def run_case(exe: Path, size: tuple[int, int], case: str) -> dict:
    if case == "picker":
        res = run_picker_case(exe, size)
        return res
    if case == "stream_latency":
        return run_stream_latency_case(exe, size)
    if case == "resize_mouse":
        return run_resize_mouse_case(exe, size)
    if case == "fuzz_2200":
        return run_fuzz_2200_case(exe, size)
    if case == "errors_and_modes":
        return run_errors_and_modes_case(exe, size)
    if case == "tabs_leak":
        return run_tabs_leak_case(exe, size)
    if case == "captures":
        return run_captures_case(exe, size)
    raise ValueError(f"Unknown case: {case}")


def parse_size(raw: str) -> tuple[int, int]:
    cols_s, rows_s = raw.lower().split("x", 1)
    return int(cols_s), int(rows_s)


def main() -> None:
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--exe", type=Path, required=True)
    cli.add_argument(
        "--case",
        default="picker",
        choices=[
            "picker",
            "stream_latency",
            "resize_mouse",
            "fuzz_2200",
            "errors_and_modes",
            "tabs_leak",
            "captures",
            "all",
        ],
    )
    cli.add_argument("--size", default="120x30")
    cli.add_argument("--out", type=Path)
    cli.add_argument("--frames-dir", type=Path)
    args = cli.parse_args()
    exe = args.exe.resolve(strict=True)
    size = parse_size(args.size)

    if args.case != "all":
        result = run_case(exe, size, args.case)
        if args.case == "captures" and args.frames_dir and "frames" in result:
            args.frames_dir.mkdir(parents=True, exist_ok=True)
            for fname, ftext in result["frames"].items():
                (args.frames_dir / f"{fname}.txt").write_text(ftext, encoding="utf-8")
        if args.out:
            args.out.write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8")
        if args.case == "picker":
            check(result)
        print(
            json.dumps(
                {k: v for k, v in result.items() if k not in ("picker_frame", "frames")},
                ensure_ascii=False,
            )
        )
        return

    sizes = [(40, 14), (80, 24), (99, 24), (100, 24), (118, 30), (120, 30), (140, 36)]
    summary: dict = {"version": exe_version(exe), "platform": sys.platform, "picker": [], "cases": {}}
    for sz in sizes:
        res = run_picker_case(exe, sz)
        check(res)
        assert res["rail_visible"] == (sz[0] >= 100), f"rail_visible mismatch at {sz}"
        res_clean = {k: v for k, v in res.items() if k != "picker_frame"}
        summary["picker"].append(res_clean)
        print(f"picker {sz[0]}x{sz[1]}: OK {res_clean['visible_items']} ({res_clean['duration_s']}s)", flush=True)

    for cname in ("stream_latency", "resize_mouse", "fuzz_2200", "errors_and_modes", "tabs_leak", "captures"):
        res = run_case(exe, (120, 30), cname)
        if cname == "captures" and args.frames_dir:
            args.frames_dir.mkdir(parents=True, exist_ok=True)
            for fname, ftext in res["frames"].items():
                (args.frames_dir / f"{fname}.txt").write_text(ftext, encoding="utf-8")
        res_store = {k: v for k, v in res.items() if k != "frames"}
        summary["cases"][cname] = res_store
        print(f"{cname}: OK {res_store}", flush=True)

    if args.out:
        args.out.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
