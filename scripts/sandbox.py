"""Run Hydra with a fresh workspace and a host-side, fixed-route API relay.

Requires Python 3.10+ and a local Linux Docker daemon. OpenRouter uses the OpenAI SDK.
"""

import argparse
import contextlib
import http.client
import http.server
import json
import os
from pathlib import Path
import socketserver
import subprocess
import sys
import tempfile
import termios
import threading
from urllib.parse import urlsplit
import uuid


DEFAULTS = {
    "perplexity": ("https://api.perplexity.ai/orchestrator/v1", "PERPLEXITY_API_KEY"),
    "openai": ("https://api.openai.com/v1", "OPENAI_API_KEY"),
    "openrouter": ("https://openrouter.ai/api/v1", "OPENROUTER_API_KEY"),
    "custom": ("", "HYDRA_API_KEY"),
}
CHAT = "/v1/chat/completions"
LIMIT = 32 * 1024 * 1024
FIELDS = {
    CHAT: {"model", "messages", "tools", "tool_choice", "stream", "stream_options", "reasoning",
           "reasoning_effort", "max_tokens", "max_completion_tokens"},
    "/search": {"query", "max_results", "max_tokens_per_page",
                "search_domain_filter", "search_recency_filter"},
    "/v1/context": {"urls", "formats", "highlights", "max_age_seconds"},
}


def routes(args):
    root, variable = DEFAULTS[args.provider]
    if args.base_url:
        if args.provider != "custom":
            raise ValueError("--base-url requires --provider custom")
        root = args.base_url.rstrip("/")
    parsed = urlsplit(root)
    if not parsed.hostname or parsed.username is not None or parsed.query or parsed.fragment:
        raise ValueError("supply an API root without credentials, query or fragment")
    if parsed.scheme != "https" and not (
        parsed.scheme == "http" and parsed.hostname in {"localhost", "127.0.0.1", "::1"}
    ):
        raise ValueError("HTTPS is required except on loopback")
    key = os.environ.get(variable)
    if not key and args.provider != "custom":
        raise ValueError(f"set {variable} on the host")
    result = {CHAT: (root + "/chat/completions", key)}
    if args.search:
        retrieval = os.environ.get("PERPLEXITY_API_KEY")
        if not retrieval:
            raise ValueError("set PERPLEXITY_API_KEY for --search")
        for path in ("/search", "/v1/context"):
            result[path] = ("https://api.perplexity.ai" + path, retrieval)
    return result


def openrouter_client(key):
    try:
        from openai import DefaultHttpxClient, OpenAI
    except ImportError:
        raise ValueError(
            "OpenRouter requires the openai package: python3 -m pip install 'openai>=2,<4'"
        ) from None
    # Do not forward ambient OpenAI account metadata to a different provider.
    if os.environ.get("OPENAI_CUSTOM_HEADERS"):
        raise ValueError("unset OPENAI_CUSTOM_HEADERS when using OpenRouter")
    client = OpenAI(
        api_key=key, base_url=DEFAULTS["openrouter"][0], max_retries=0, timeout=600,
        http_client=DefaultHttpxClient(follow_redirects=False, trust_env=False),
    )
    client.organization = client.project = None
    return client


def openrouter_post(client, data, forward):
    from openai import APIStatusError
    data = data.copy()
    extra = {"reasoning": data.pop("reasoning")} if "reasoning" in data else {}
    try:
        with client.chat.completions.with_streaming_response.create(**data, extra_body=extra) as response:
            if data["stream"] and response.headers.get("content-type", "").startswith("text/event-stream"):
                forward(response.iter_bytes())
                return None
            output = bytearray()
            for chunk in response.iter_bytes(chunk_size=65536):
                if len(output) + len(chunk) > LIMIT:
                    return 502, b"{}", ""
                output.extend(chunk)
            return response.status_code, bytes(output), ""
    except APIStatusError as exc:
        return exc.status_code, b"{}", exc.response.headers.get("Retry-After", "")
    except Exception:
        # SDK exceptions may contain provider response bodies or request details.
        return 502, b"{}", ""


class Relay(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True
    request_queue_size = 32

    def __init__(self, path, args):
        self.routes = routes(args)
        self.openrouter = (openrouter_client(self.routes[CHAT][1])
                           if args.provider == "openrouter" else None)
        self.model = args.model
        self.cap = args.max_tokens
        self.remaining = args.max_requests
        self.lock = threading.Lock()
        self.slots = threading.BoundedSemaphore(16)
        super().__init__(str(path), Handler)
        os.chmod(path, 0o600)

    def process_request(self, request, address):
        if self.slots.acquire(blocking=False):
            super().process_request(request, address)
        else:
            self.shutdown_request(request)

    def process_request_thread(self, request, address):
        try:
            super().process_request_thread(request, address)
        finally:
            self.slots.release()

    def handle_error(self, request, client_address):
        # A disconnected client must not produce tracebacks with request data.
        print("Relay request interrupted", file=sys.stderr)

    def server_close(self):
        super().server_close()
        if self.openrouter is not None:
            self.openrouter.close()


class Handler(http.server.BaseHTTPRequestHandler):
    timeout = 30

    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path not in self.server.routes:
            return self.send_error(404)
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= LIMIT or self.headers.get("Transfer-Encoding"):
                return self.send_error(413)
            data = json.loads(self.rfile.read(size))
            if not isinstance(data, dict) or data.keys() - FIELDS[self.path]:
                return self.send_error(400)
            if self.path == CHAT:
                caps = [data[k] for k in ("max_tokens", "max_completion_tokens") if k in data]
                plain = data.get("stream") is False and "stream_options" not in data
                streaming = (data.get("stream") is True
                             and data.get("stream_options") == {"include_usage": True}
                             and data["stream_options"]["include_usage"] is True)
                if (data.get("model") != self.server.model or not (plain or streaming)
                        or len(caps) != 1 or type(caps[0]) is not int
                        or not 0 < caps[0] <= self.server.cap):
                    return self.send_error(400)
            elif self.path == "/search" and not isinstance(data.get("query"), str):
                return self.send_error(400)
            elif self.path == "/v1/context":
                urls = data.get("urls")
                if not isinstance(urls, list) or len(urls) != 1 or not isinstance(urls[0], str):
                    return self.send_error(400)
            payload = json.dumps(data, allow_nan=False).encode()
        except (ValueError, RecursionError, OverflowError):
            return self.send_error(400)
        with self.server.lock:
            if self.server.remaining <= 0:
                return self.send_error(403)
            self.server.remaining -= 1

        # Construct the request afresh. Never forward user-controlled headers,
        # destinations, redirects, error bodies or upstream cookies.
        if self.path == CHAT and self.server.openrouter is not None:
            result = openrouter_post(self.server.openrouter, data, self.forward)
            if result is not None and not getattr(self, "forwarding", False):
                self.reply(*result)
            return
        url, key = self.server.routes[self.path]
        target = urlsplit(url)
        connection = (http.client.HTTPSConnection if target.scheme == "https"
                      else http.client.HTTPConnection)
        headers = {"Content-Type": "application/json", "User-Agent": "hydra/0.1"}
        if key:
            headers["Authorization"] = "Bearer " + key
        try:
            with contextlib.closing(connection(target.hostname, target.port, timeout=600)) as conn:
                conn.request("POST", target.path, payload, headers)
                response = conn.getresponse()
                if (self.path == CHAT and data["stream"] and response.status == 200
                        and response.headers.get_content_type() == "text/event-stream"):
                    return self.forward(iter(lambda: response.read1(16384), b""))
                output = response.read(LIMIT + 1) if response.status == 200 else b"{}"
                if len(output) > LIMIT:
                    return self.send_error(502)
                retry = response.getheader("Retry-After", "")
        except (OSError, ValueError, http.client.HTTPException):
            if getattr(self, "forwarding", False):
                return
            return self.send_error(502)
        self.reply(response.status, output, retry)

    def forward(self, chunks):
        # Never copy upstream headers. A dropped/oversize stream ends before
        # [DONE], so the client cannot execute a partial tool batch.
        self.forwarding = True
        self.close_connection = True
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Connection", "close")
        self.end_headers()
        remaining = LIMIT
        for chunk in chunks:
            remaining -= len(chunk)
            if remaining < 0:
                return
            self.wfile.write(chunk)
            self.wfile.flush()

    def reply(self, status, output, retry):
        self.send_response(status)
        if retry.isascii() and retry.isdigit() and len(retry) <= 5:
            self.send_header("Retry-After", retry)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(output)))
        self.end_headers()
        self.wfile.write(output)


@contextlib.contextmanager
def serving(args):
    with tempfile.TemporaryDirectory(prefix="hydra-") as directory:
        path = Path(directory) / "api.sock"
        with Relay(path, args) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                yield path
            finally:
                server.shutdown()
                thread.join()


def options(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("task", nargs="?", help="if omitted, read from stdin")
    parser.add_argument("-i", "--interactive", action="store_true",
                        help="chat with the same peers across turns in one sandbox")
    parser.add_argument("--model", required=True)
    parser.add_argument("--light", action="store_true", help="use a light background in split view (default: dark)")
    parser.add_argument("--plain", action="store_true", help="disable the split view and streaming")
    parser.add_argument("--provider", choices=DEFAULTS, default="perplexity")
    parser.add_argument("--base-url", help="inference root for --provider custom")
    parser.add_argument("--search", action="store_true", help="enable Perplexity retrieval")
    parser.add_argument("--effort")
    parser.add_argument("--legacy-tokens", action="store_true")
    parser.add_argument("--peers", type=int, default=1)
    parser.add_argument("--steps", type=int, default=100)
    parser.add_argument("--max-tokens", type=int, default=32768)
    parser.add_argument("--context-window", type=int, default=262144)
    parser.add_argument("--deadline", type=int, default=1800,
                        help="seconds for the whole run or session, including idle time")
    parser.add_argument("--max-requests", type=int, default=200,
                        help="aggregate relay cap, including retries and retrieval")
    args = parser.parse_args(argv)
    if args.interactive and args.task is not None:
        parser.error("enter tasks at the prompt instead of passing a task with --interactive")
    if args.max_requests < 1 or args.deadline < 1:
        parser.error("request cap and deadline must be positive")
    return args


def runner_args(args):
    result = ["--allow-shell", "--provider", args.provider, "--model", args.model,
              "--search" if args.search else "--no-search", "--log-dir", "run"]
    for name in ("peers", "steps", "max_tokens", "context_window", "deadline", "effort"):
        value = getattr(args, name)
        if value is not None:
            result += ["--" + name.replace("_", "-"), str(value)]
    if args.legacy_tokens:
        result.append("--legacy-tokens")
    if args.plain:
        result.append("--plain")
    if args.light:
        result.append("--light")
    return result


def main():
    args = options()
    if os.getuid() == 0:
        sys.exit("Run the launcher as a non-root user.")
    data = None
    tty = args.interactive and sys.stdin.isatty() and sys.stdout.isatty()
    if not args.interactive:
        task = args.task if args.task is not None else sys.stdin.read()
        if not task.strip():
            sys.exit("Task must not be empty.")
        data = task.encode()
    name = "hydra-" + uuid.uuid4().hex
    with serving(args) as path:
        parent = Path.cwd() / ".hydra"
        parent.mkdir(mode=0o700, exist_ok=True)
        work = tempfile.mkdtemp(prefix="run-", dir=parent)
        print(f"Output directory: {work}", file=sys.stderr)
        command = [
            "docker", "run", "--name", name, "--rm", "--pull=never", "-i",
            *(["-t"] if tty else []),
            "--network=none", "--cap-drop=ALL", "--security-opt=no-new-privileges",
            "--read-only", "--tmpfs=/tmp:rw,nodev,nosuid,size=256m", "--pids-limit=192",
            "--memory=2g", "--cpus=2", "--user", f"{os.getuid()}:{os.getgid()}",
            "--mount", f"type=bind,src={work},dst=/work",
            "--mount", f"type=bind,src={path},dst=/run/api.sock,readonly",
            "-e", "HYDRA_SOCKET=/run/api.sock", "-e", "HYDRA_BLOCKED_HOSTS",
            "--entrypoint", "hydra", "hydra:local", "chat" if args.interactive else "run",
            *runner_args(args),
        ]
        # A timeout kills the Docker client before it can restore raw mode.
        original = termios.tcgetattr(sys.stdin) if tty else None
        try:
            return subprocess.run(command, input=data, timeout=args.deadline + 30).returncode
        except (KeyboardInterrupt, subprocess.TimeoutExpired):
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, check=False)
            return 130
        finally:
            if original is not None:
                termios.tcsetattr(sys.stdin, termios.TCSANOW, original)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError) as exc:
        sys.exit(str(exc))
