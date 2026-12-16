"""Exercise the real host relay with a scripted local Chat Completions provider."""

import contextlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

from scripts import sandbox

ROOT = Path(__file__).resolve().parents[1]
TRACE = [json.loads(line) for line in (ROOT / "examples/solo.jsonl").read_text().splitlines()]
STREAM = b'data: {"choices":[{"delta":{"content":"fixture"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append((self.path, self.headers.get("Authorization"), body))
        self.server.last_headers = self.headers
        if self.server.status != 200:
            self.send_response(self.server.status)
            self.send_header("Location", "/must-not-follow")
            self.send_header("Retry-After", "7")
            self.end_headers()
            self.wfile.write(b"private upstream error")
            return
        if body.get("stream"):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.end_headers()
            self.wfile.write(STREAM)
            return
        index = len(self.server.calls)
        message = TRACE[1 if index == 1 else 3]
        output = json.dumps({"choices": [{
            "message": message, "finish_reason": "tool_calls" if index == 1 else "stop"
        }]}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(output)))
        self.end_headers()
        self.wfile.write(output)


@contextlib.contextmanager
def local_api():
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.calls = []
        server.status = 200
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server, ["--provider", "custom", "--model", "fixture",
                                 "--base-url", f"http://127.0.0.1:{server.server_port}/v1"]
        finally:
            server.shutdown()
            thread.join()


def post(path, route, body, *, details=False):
    conn = http.client.HTTPConnection("localhost", timeout=5)
    with contextlib.closing(conn):
        conn.sock = socket.socket(socket.AF_UNIX)
        conn.sock.settimeout(5)
        conn.sock.connect(str(path))
        conn.request("POST", route, json.dumps(body), {"Authorization": "Bearer ignored"})
        response = conn.getresponse()
        output = response.read()
        if details:
            return response.status, response.getheader("Retry-After"), output
        return response.status


class SandboxTests(unittest.TestCase):
    @unittest.skipUnless(importlib.util.find_spec("openai"), "requires the OpenRouter SDK dependency")
    @patch.dict(os.environ, {"OPENROUTER_API_KEY": "router-only", "OPENAI_ORG_ID": "not-forwarded",
                             "OPENAI_PROJECT_ID": "not-forwarded", "OPENAI_CUSTOM_HEADERS": ""})
    def test_openrouter_relay(self):
        with local_api() as (server, flags):
            calls = server.calls
            args = sandbox.options(["--provider", "openrouter", "--model", "example/test",
                                    "--max-tokens", "128", "--max-requests", "5"])
            body = {"model": args.model, "messages": [{"role": "user", "content": "check"}],
                    "stream": False, "max_completion_tokens": 128, "reasoning": {"effort": "low"}}
            with patch.dict(sandbox.DEFAULTS, {"openrouter": (flags[-1], "OPENROUTER_API_KEY")}), \
                    sandbox.serving(args) as sock:
                for change in ({"model": "other"}, {"max_completion_tokens": 129},
                               {"extra_headers": {"X-Test": "bad"}}, {"extra_body": {"model": "other"}}):
                    self.assertEqual(post(sock, sandbox.CHAT, body | change), 400)
                status, _, payload = post(sock, sandbox.CHAT, body, details=True)
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(payload)["choices"][0]["finish_reason"], "tool_calls")
                self.assertEqual(calls, [("/v1/chat/completions", "Bearer router-only", body)])
                for name in ("OpenAI-Organization", "OpenAI-Project"):
                    self.assertNotIn(name, server.last_headers)
                stream = body | {"stream": True, "stream_options": {"include_usage": True}}
                self.assertEqual(post(sock, sandbox.CHAT, stream, details=True), (200, None, STREAM))
                self.assertEqual(calls[-1][2], stream)
                for code in (307, 402, 429):
                    server.status = code
                    self.assertEqual(post(sock, sandbox.CHAT, body, details=True), (code, "7", b"{}"))
                self.assertEqual(post(sock, sandbox.CHAT, body), 403)
                self.assertEqual(len(calls), 5)
                self.assertTrue(all(path == "/v1/chat/completions" for path, _, _ in calls))

    @patch.dict(os.environ, {"HYDRA_API_KEY": "inference-only", "PERPLEXITY_API_KEY": "search-only"})
    def test_fixed_destinations(self):
        with local_api() as (server, flags):
            calls = server.calls
            args = sandbox.options([*flags, "--max-requests", "1"])
            with sandbox.serving(args) as sock:
                body = {"model": "fixture", "messages": [], "max_tokens": 128, "stream": False}
                self.assertEqual(post(sock, "/search", {}), 404)
                self.assertEqual(post(sock, "/v1/context", {}), 404)
                for change in ({"model": "other"}, {"max_tokens": 999999}, {"stream": True},
                               {"stream_options": {"include_usage": True}},
                               {"stream": True, "stream_options": {"include_usage": 1}},
                               {"stream": True, "stream_options": {"include_usage": True, "extra": 1}},
                               {"max_completion_tokens": 8}, {"unknown": 1}):
                    self.assertEqual(post(sock, sandbox.CHAT, body | change), 400)
                self.assertEqual(post(sock, sandbox.CHAT, body), 200)
                self.assertEqual(post(sock, sandbox.CHAT, body), 403)
            self.assertEqual(calls, [(sandbox.CHAT, "Bearer inference-only", body)])
            args.search = True
            self.assertEqual(sandbox.routes(args)["/search"], ("https://api.perplexity.ai/search", "search-only"))
            self.assertEqual(sandbox.routes(args)["/v1/context"], ("https://api.perplexity.ai/v1/context", "search-only"))

    def test_provider_defaults(self):
        for provider, (url, env) in sandbox.DEFAULTS.items():
            if provider == "custom":
                continue
            with patch.dict(os.environ, {env: "fixture-key"}, clear=True):
                args = sandbox.options(["--provider", provider, "--model", "fixture"])
                self.assertEqual(sandbox.routes(args), {sandbox.CHAT: (url + "/chat/completions", "fixture-key")})

    def exercise(self, docker, interactive=False):
        with local_api() as (server, flags), tempfile.TemporaryDirectory() as work:
            calls = server.calls
            if interactive:
                flags += ["--interactive", "--peers", "2"]
            with contextlib.ExitStack() as stack:
                if docker:
                    command = [sys.executable, ROOT / "scripts/sandbox.py", *flags]
                    env = {**os.environ, "HYDRA_API_KEY": "host-only"}
                else:
                    args = sandbox.options(flags)
                    stack.enter_context(patch.dict(os.environ, {"HYDRA_API_KEY": "host-only"}))
                    sock = stack.enter_context(sandbox.serving(args))
                    binary = os.environ.get("HYDRA_BIN", ROOT / "target/debug/hydra")
                    command = [binary, "chat" if interactive else "run", *sandbox.runner_args(args)]
                    env = {"HYDRA_SOCKET": str(sock), "PATH": "/usr/bin:/bin"}
                prompts = TRACE[0]["content"]
                if interactive:
                    prompts += "\nNow check it.\n/usage\n/exit\n"
                result = subprocess.run(command, cwd=work, env=env, text=True, timeout=45,
                                        input=prompts, capture_output=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            expected = [TRACE[3]["content"]] * (2 if interactive else 1)
            self.assertEqual(result.stdout.strip(), "\n".join(expected))
            self.assertEqual(len(calls), 5 if interactive else 2)
            if interactive:
                self.assertIn("5 responses", result.stderr)
                for _, _, body in calls[-2:]:
                    history = [m.get("content") for m in body["messages"]]
                    self.assertIn(TRACE[3]["content"], history)
                    self.assertIn("Now check it.", history)
                self.assertEqual(len(list(Path(work).rglob("events.jsonl"))), 2)
            for path, key, _ in calls:
                self.assertEqual((path, key), (sandbox.CHAT, "Bearer host-only"))
            tool = next(m for _, _, body in calls for m in body["messages"] if m["role"] == "tool")
            self.assertEqual(tool["tool_call_id"], TRACE[2]["tool_call_id"])
            self.assertIn(TRACE[2]["content"], tool["content"])
            events = next(Path(work).rglob("events.jsonl"))
            self.assertNotIn("host-only", events.read_text())

    def test_real_cli_with_relay(self):
        self.exercise(False)

    def test_chat_with_relay(self):
        self.exercise(False, interactive=True)

    @unittest.skipUnless(os.environ.get("HYDRA_DOCKER_TEST") == "1", "requires built image")
    def test_container(self):
        self.exercise(True)

    @unittest.skipUnless(os.environ.get("HYDRA_DOCKER_TEST") == "1", "requires built image")
    def test_container_chat(self):
        self.exercise(True, interactive=True)
