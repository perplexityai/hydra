"""Exercise a four-peer terminal and the host relay using only local fixtures."""
import contextlib
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time
import unittest
from unittest.mock import patch

from scripts import sandbox

ROOT = Path(__file__).resolve().parents[1]
BIN = os.environ.get("HYDRA_BIN", ROOT / "target/debug/hydra")
SNIPPET = "NASA launch record: " + "long evidence " * 300 + "end of original excerpt"


class Streams(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/search":
            if self.server.mode != "timeline":
                self.server.release.wait(12)
            body = json.dumps({"results": [
                {"title": "Fixture", "url": "https://example.org", "snippet": SNIPPET},
                {"title": "Second", "url": "https://example.net", "snippet": "Other evidence"},
            ]}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        messages = data["messages"]
        peer = re.search(r"You are (peer_\d+)", messages[0]["content"])[1]
        self.server.calls.append((peer, data))
        self.send_response(200)
        if self.server.mode == "json":
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            message = {"role": "assistant", "content": f"{peer} complete"}
            self.wfile.write(json.dumps({"choices": [{"message": message, "finish_reason": "stop"}]}).encode())
            return
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.end_headers()

        def send(delta, finish=None):
            event = {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.flush()

        def tool(name, args):
            send({"tool_calls": [{"index": 0, "id": "tool_1", "type": "function",
                                  "function": {"name": name, "arguments": ""}}]})
            send({"tool_calls": [{"index": 0, "function": {"arguments": json.dumps(args)}}]})
            send({}, "tool_calls")

        send({"role": "assistant"})
        if self.server.mode == "disconnect":
            tool("write", {"file_path": peer, "content": "must not run"})
            return  # A syntactically valid tool batch but no [DONE].
        if self.server.mode == "hold":
            send({"content": "Still streaming"})
            self.server.release.wait(12)
            return
        if any(m["role"] == "tool" for m in messages):
            if self.server.mode == "timeline" and peer == "peer_2":
                send({"reasoning_content": "Check the date."})
                self.server.release.wait(12)
            send({"content": f"{peer} complete"}, "stop")
        elif peer == "peer_0":
            send({"reasoning_content": "Await the launch dates."})
            tool("wait_messages", {"timeout_ms": 10000})
        elif peer == "peer_1":
            send({"reasoning_content": "Checking the launch chronology."})
            self.server.release.wait(12)
            send({"content": "Chronology verified."}, "stop")
        elif peer == "peer_2":
            tool("exec", {"code": 'text(await tools.search_web({query:"Voyager 2 NASA"}))'})
        else:
            send({"content": "Preparing the New Horizons comparison."})
            self.server.release.wait(12)
            send({"content": " Done."}, "stop")
        self.wfile.write(b'data: {"choices":[],"usage":{"prompt_tokens":235,"completion_tokens":41}}\n\n')
        self.wfile.write(b'data: [DONE]\n\n')


@contextlib.contextmanager
def fixture(mode="team"):
    with ThreadingHTTPServer(("127.0.0.1", 0), Streams) as server:
        server.calls = []
        server.mode = mode
        server.release = threading.Event()
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server, f"http://127.0.0.1:{server.server_port}"
        finally:
            server.release.set()
            server.shutdown()
            thread.join()


def read_until(fd, *needles):
    buf = bytearray()
    deadline = time.monotonic() + 8
    while not all(n in buf for n in needles):
        if not select.select([fd], [], [], max(0, deadline-time.monotonic()))[0]:
            raise AssertionError((needles, buf[-2500:]))
        buf.extend(os.read(fd, 65536))
    return buf


def resize(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))


class GridTests(unittest.TestCase):
    @contextlib.contextmanager
    def terminal(self, command, env, cwd):
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        self.addCleanup(os.close, slave)
        resize(slave, 28, 120)
        with subprocess.Popen(command, stdin=slave, stdout=slave, stderr=slave,
                              env=env, cwd=cwd) as process:
            try:
                yield master, process
            finally:
                if process.poll() is None:
                    process.kill()

    def test_chat_switch_and_interrupt(self):
        with fixture("hold") as (server, url), tempfile.TemporaryDirectory() as tmp:
            command = [BIN, "chat", "--allow-shell", "--provider", "custom", "--model", "fixture",
                       "--base-url", url, "--no-search", "--peers", "2"]
            with self.terminal(command, {"PATH": "/usr/bin:/bin", "TERM": "xterm"}, tmp) as (fd, proc):
                read_until(fd, "hydra › ".encode())
                os.write(fd, b"/new 4\n")
                read_until(fd, b"peer_3", "hydra › ".encode())
                os.write(fd, b"Check the launches\n")
                read_until(fd, b"\x1b[?1049h", b"Still streaming")
                proc.send_signal(signal.SIGINT)
                read_until(fd, b"\x1b[?25h\x1b[?1049l", b"Interrupted", "hydra › ".encode())
                server.release.set()
                os.write(fd, b"/exit\n")
                self.assertEqual(proc.wait(timeout=5), 0)

    def test_plain_pipes_and_providers_that_ignore_streaming(self):
        with fixture("json") as (server, url):
            args = [BIN, "run", "Compare", "--allow-shell", "--provider", "custom",
                    "--model", "fixture", "--base-url", url, "--no-search", "--peers", "4"]
            env = {"PATH": "/usr/bin:/bin", "TERM": "xterm"}
            for kind in ("pipe", "plain", "json"):
                server.calls.clear()
                with self.subTest(kind=kind), tempfile.TemporaryDirectory() as tmp:
                    if kind == "pipe":
                        result = subprocess.run(args, env=env, cwd=tmp, capture_output=True,
                                                stdin=subprocess.DEVNULL, timeout=10, check=True)
                        self.assertEqual(result.stdout, b"peer_0 complete\n")
                        output = result.stderr
                    else:
                        command = args + (["--plain"] if kind == "plain" else [])
                        with self.terminal(command, env, tmp) as (fd, proc):
                            output = read_until(fd, b"peer_0 complete")
                            self.assertEqual(proc.wait(timeout=5), 0)
                    self.assertEqual(b"\x1b[?1049h" in output, kind == "json")
                    self.assertEqual(len(server.calls), 4)
                    for _, req in server.calls:
                        self.assertEqual(req["stream"], kind == "json")
                        self.assertEqual("stream_options" in req, kind == "json")
                        self.assertNotIn("This is an interactive session", req["messages"][0]["content"])

    def test_disconnect_does_not_execute_a_complete_looking_call(self):
        with fixture("disconnect") as (server, url), tempfile.TemporaryDirectory() as tmp:
            command = [BIN, "run", "Test", "--allow-shell", "--provider", "custom", "--model", "fixture",
                       "--base-url", url, "--no-search", "--peers", "4", "--steps", "1"]
            with self.terminal(command, {"PATH": "/usr/bin:/bin", "TERM": "xterm"}, tmp) as (fd, proc):
                read_until(fd, b"\x1b[?1049l", b"incomplete inference stream")
                self.assertNotEqual(proc.wait(timeout=5), 0)
            self.assertEqual(len(server.calls), 4)
            self.assertFalse(list(Path(tmp).glob("peer_*")))

    def test_four_peers_share_one_screen(self):
        with fixture() as (server, url), tempfile.TemporaryDirectory() as tmp:
            args = sandbox.options(["--model", "fixture", "--peers", "4", "--search"])
            routes = {path: (url+path, "local") for path in [sandbox.CHAT, "/search"]}
            with patch.object(sandbox, "routes", return_value=routes), sandbox.serving(args) as sock:
                command = [BIN, "run", "Compare three launches", *sandbox.runner_args(args)]
                env = {"HYDRA_SOCKET": str(sock), "TERM": "xterm", "PATH": "/usr/bin:/bin"}
                with self.terminal(command, env, tmp) as (master, process):
                    try:
                        frame = read_until(master, b"Waiting: messages", b"Search: Voyager 2 NASA",
                                           b"Checking the launch", b"Preparing the New Horizons",
                                           b"2 active   2 waiting", b"235 in  41 out")
                        self.assertIn(b"\x1b[?1049h", frame)
                        for n in range(4):
                            self.assertIn(f"peer_{n}".encode(), frame)
                        resize(master, 10, 45)
                        read_until(master, b"resize to")
                        resize(master, 24, 90)
                        read_until(master, b"Waiting: messages", b"Checking the launch")
                        server.release.set()
                        result = read_until(master, b"\x1b[?1049l", b"peer_0 complete")
                        self.assertLess(result.index(b"\x1b[?1049l"), result.rindex(b"peer_0 complete"))
                        trail = result.split(b"\x1b[?1049l")[-1]
                        self.assertIn(b"2 hits", trail)
                        self.assertNotIn(b"end of original excerpt", trail)
                        self.assertNotIn(b"Think:", trail)
                        self.assertEqual(process.wait(timeout=5), 0)
                    finally:
                        server.release.set()
            self.assertEqual(len(server.calls), 6)
            for peer, request in server.calls:
                self.assertTrue(request["stream"])
                self.assertEqual(request["stream_options"], {"include_usage": True})
            results = [m["content"] for peer, req in server.calls if peer == "peer_2"
                       for m in req["messages"] if m["role"] == "tool"]
            self.assertEqual(len(results), 1)
            self.assertIn("example.org", results[0])
            self.assertIn(SNIPPET, results[0])
            self.assertIn("Other evidence", results[0])
            usage = json.loads((Path(tmp)/"run/usage.json").read_text())
            self.assertEqual(usage["model"]["completion_tokens"], 6*41)

    def test_timeline_survives_waits_and_can_be_reviewed_without_inference(self):
        with fixture("timeline") as (server, url), tempfile.TemporaryDirectory() as tmp:
            args = sandbox.options(["--model", "fixture", "--peers", "4", "--search"])
            routes = {path: (url + path, "local") for path in [sandbox.CHAT, "/search"]}
            with patch.object(sandbox, "routes", return_value=routes), sandbox.serving(args) as sock:
                command = [BIN, "chat", *sandbox.runner_args(args)]
                env = {"HYDRA_SOCKET": str(sock), "TERM": "xterm", "PATH": "/usr/bin:/bin"}
                prompt = "hydra › ".encode()
                with self.terminal(command, env, tmp) as (fd, process):
                    read_until(fd, prompt)
                    os.write(fd, b"Compare launches\n")
                    frame = read_until(fd, b"Await the launch dates.", b"Waiting: messages",
                                       b"Search: Voyager 2 NASA", b"2 hits", b"NASA launch record:",
                                       b"Check the date.", "…".encode())
                    self.assertNotIn(b"end of original excerpt", frame)
                    self.assertNotIn(b"Other evidence", frame)
                    server.release.set()
                    read_until(fd, b"\x1b[?1049l", b"peer_0 complete", b"/timeline to review", prompt)
                    os.write(fd, b"/timeline 2\n")
                    review = read_until(fd, b"Finished", prompt)
                    self.assertLess(review.index(b"Search: Voyager"), review.index(b"NASA launch record"))
                    self.assertLess(review.index(b"NASA launch record"), review.index(b"Check the date"))
                    self.assertNotIn(b"peer_0", review)
                    self.assertNotIn(b"end of original excerpt", review)
                    self.assertNotIn(b"Other evidence", review)
                    os.write(fd, b"/timeline\n")
                    read_until(fd, b"peer_0", b"peer_1", b"peer_2", b"peer_3", prompt)
                    os.write(fd, b"/new\n")
                    read_until(fd, b"Cleared chat history", prompt)
                    os.write(fd, b"/timeline\n")
                    read_until(fd, b"No split-view timeline", prompt)
                    os.write(fd, b"/exit\n")
                    self.assertEqual(process.wait(timeout=5), 0)
            self.assertEqual(len(server.calls), 6)
