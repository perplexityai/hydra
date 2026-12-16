# Hydra guide

[Install and run](../README.md#install) · [Chat](#interactive-chat) · [Providers](#other-ways-to-run-hydra) · [Limits and traces](#budgets-peers-and-traces) · [Docker](#docker-sandbox) · [Tests](#offline-tests)

Hydra is a research harness for one agent or a team of peers. Each peer has a
conversation and a JavaScript runtime. Peers exchange messages, work in the same
directory, and can inspect earlier work after context compaction. The coordinator
writes the final answer.

The Rust CLI runs the agent loop locally. Inference uses **OpenAI-compatible
Chat Completions**. You can use Perplexity, OpenAI, OpenRouter, or a compatible
server you operate. Web research is optional and uses Perplexity Search and
Context independently of the inference provider. There is no browser automation.

> **Run in isolation.** Native Hydra can run Bash and read and write files with
> your permissions. A working directory is not a sandbox. Use a disposable
> environment or follow the [Docker instructions](#docker-sandbox) instead.

## Run a research task

[Install Hydra](../README.md#install) and set `PERPLEXITY_API_KEY` for
[Orchestrator](https://docs.perplexity.ai/docs/orchestrator/quickstart),
Search and Context. The native CLI needs neither Python nor Docker.

Pass a prompt to `hydra run` or omit it to read from stdin. Here, one
coordinator and one worker share the task. The coordinator writes the
final answer to stdout.

```sh
hydra run --allow-shell --model perplexity/hydra-1-flash \
  --peers 2 --steps 12 --max-tokens 8192 \
  "Research the latest developments in nuclear fusion."
```

Peers work in the current directory unless you set `--cwd`. Hydra prints the
[trace directory](#budgets-peers-and-traces) to stderr. By default, it's
`.hydra/<id>/` inside the working directory.

### Check the result against a known answer

The [Voyager task](../examples/voyager.txt) asks each peer to research one launch.
The coordinator reads the other peer's file and compares the dates in JavaScript.
Run this from a checkout of the repository, or save the linked prompt locally
and adjust the input path.

```sh
hydra run --allow-shell --model perplexity/hydra-1-flash \
  --search --peers 2 --steps 6 --max-tokens 4096 --context-window 65536 \
  --deadline 180 < examples/voyager.txt
```

Expected result: [Voyager 2](https://science.nasa.gov/mission/voyager/voyager-2/)
launched on August 20, 1977, **16 calendar days** before
[Voyager 1](https://science.nasa.gov/mission/voyager/voyager-1/) on September 5.
For a scripted run without credentials or live requests, see [offline tests](#offline-tests).

## Interactive chat

Start a session with one coordinator and three workers:

```sh
hydra chat --allow-shell --model perplexity/hydra-1-flash \
  --peers 4 --steps 12 --max-tokens 8192
```

Try these prompts one at a time:

```text
hydra › Compare the Voyager 1, Voyager 2 and New Horizons launches. Assign one mission per worker and verify the dates with NASA.
hydra › /peers
hydra › /peer 1
hydra › Calculate the gaps between launches and save the comparison to launches.csv.
hydra › /usage
hydra › /exit
```

With **2 to 16 peers**, both `hydra chat` and `hydra run` open a split view
for each task, with one pane per peer. Four peers form a 2×2 grid in a
terminal at least 72 columns wide and 16 rows tall. Eight peers use two
columns of four when the terminal is at least 27 rows tall. Larger teams add rows
and columns (up to 4×4), using fewer columns in a narrow terminal, and need
six more rows of height for each row of panes. The coordinator is at top
left; each worker keeps its own pane. Each pane
scrolls through a timestamped timeline of reasoning (when the provider
returns it), text and tool calls. The header shows what the peer is doing
now. Waiting and finished peers keep their history visible but dimmed.

When the terminal is wide enough, a message board on the right shows recent
successful `send_message` calls. Each entry shows the sender, recipients,
elapsed time and an excerpt of the message. Widen the terminal to bring
the board back without losing messages from the current turn.

Each search shows the query, hit count and at most one line from a returned
summary (or title if there is no summary). Only the display is shortened;
the tools and model still get the full results. When the grid closes,
`hydra run` leaves up to six recent actions in the terminal before the
coordinator's answer. In chat, use `/timeline` to review the last turn
without making another model call.

Each pane counts model steps, tool starts (including nested calls) and
input/output tokens reported for completed responses this turn. A star
marks incomplete usage. Use `/usage` for session totals. Use `--plain`
to disable the grid and streaming, including when sharing a screen.
Pipes, smaller terminals and other team sizes keep the original line output.

Each prompt goes to the whole team. Each peer keeps its own conversation.
Other peers receive the coordinator's previous answer for follow-ups. The
shared files persist. Shells, cells, inboxes and step budgets start fresh on
every turn.

| Control | Action |
| --- | --- |
| `/peers` | List the team and last turn's status. |
| `/peer 1` | Read the last answer from `peer_1`. |
| `/timeline` or `/timeline 1` | Review the last split-view turn in time order, for everyone or one peer (up to 128 entries each). |
| `/usage` | Show cumulative reported tokens and tool activity, including failed turns. |
| `/new` or `/new 4` | Clear conversation and input history; optionally change team size. Keeps files, logs, usage and launcher limits. |
| Ctrl-C | Cancel the current turn. Failed and cancelled turns leave all peers' chat histories unchanged, but **do not undo** file changes or API calls. |
| `/help`, `/exit` or Ctrl-D | Show commands, or leave the session. |

Use the arrow keys to recall prompts. End a line with `\` to continue it on
the next line, or start with `//` to send a literal leading slash. Chat also
accepts one prompt per line on stdin. With pipes, only successful team answers
go to stdout; a failed turn makes the process exit nonzero when the session ends.

Each turn writes a separate trace under `turn-0001/`, `turn-0002/`, and so on
in the session's trace directory. Conversations are held in memory until exit;
the traces are for inspection, not resumable sessions.

## Other ways to run Hydra

Perplexity is the default provider. Choose a tool-capable
[Orchestrator model](https://docs.perplexity.ai/docs/orchestrator/models).
For a single peer without web retrieval, omit `--peers` and pass `--no-search`:

```sh
hydra run --allow-shell --model perplexity/hydra-1-flash --no-search \
  "Use JavaScript to sum the squares of the first five positive integers."
```

### OpenRouter

Set `OPENROUTER_API_KEY` and `OPENROUTER_MODEL` (a provider-prefixed model ID).
The example also requires `PERPLEXITY_API_KEY` for web research.

```sh
hydra run --allow-shell --provider openrouter --model "$OPENROUTER_MODEL" \
  --search --peers 2 --steps 12 \
  "Compare two ways to measure the distance to the Moon. Cite primary sources."
```

If an inference request returns HTTP 402, check the provider's credits and
prompt allowance. Even a short question also sends the instructions and tool
definitions. Reducing the output cap alone does not shorten the input.

### OpenAI

To use OpenAI without retrieval, set `OPENAI_API_KEY` and `OPENAI_MODEL`:

```sh
hydra chat --allow-shell --provider openai --model "$OPENAI_MODEL" --no-search
```

### Self-hosted server

Set `LOCAL_MODEL` and pass the server's API root, not the full completion URL.
If the server requires a key, set `HYDRA_API_KEY`.

```sh
hydra chat --allow-shell --provider custom --base-url http://127.0.0.1:8000/v1 \
  --model "$LOCAL_MODEL" --context-window 32768 --max-tokens 4096 --no-search
```

## Inference and retrieval

| Provider | API root | Default key variable |
| --- | --- | --- |
| [Perplexity Orchestrator](https://docs.perplexity.ai/api-reference/gateway-chat-completions-post) (default) | `https://api.perplexity.ai/orchestrator/v1` | `PERPLEXITY_API_KEY` |
| [OpenAI](https://platform.openai.com/docs/api-reference/chat) | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| [OpenRouter](https://openrouter.ai/docs/api/api-reference/chat/create-a-chat-completion) | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| Custom | `--base-url` (HTTPS or loopback HTTP) | `HYDRA_API_KEY` (optional) |

Hydra appends `/chat/completions` and requests one assistant response at a time.
The split view requests `stream: true` with `stream_options.include_usage`.
The native client and Docker chat relay accept Chat Completions SSE ending
in `[DONE]`, or a complete JSON response if the server ignores streaming.
For endpoints that reject streaming options, pass `--plain`.
Choose a model that supports function tools and `tool_choice: "none"`.
Hydra expects stringified JSON function arguments, unique call IDs per batch,
and a finish reason. A malformed wire batch or length stop is discarded before
dispatch. Ordinary tool errors are returned to the model. Image observations
require a vision-capable model.

Set `--effort` only for models that support it. OpenRouter receives
`reasoning.effort`; other modes receive `reasoning_effort`. Hydra preserves
[OpenRouter reasoning details](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens)
on the corresponding assistant message during tool loops. Use `--legacy-tokens`
if a server expects `max_tokens` instead of `max_completion_tokens`.

The native CLI enables retrieval when `PERPLEXITY_API_KEY` is set, regardless
of the inference provider. Use `--no-search` to disable it or `--search` to
require it. The [Docker launcher](#docker-sandbox) only enables retrieval with
`--search`. Both use the Perplexity key for retrieval, never the custom
inference key. In JavaScript cells, the agent can call:

| Code Mode function | Public request | Returned evidence |
| --- | --- | --- |
| `tools.search_web` | [Search](https://docs.perplexity.ai/api-reference/search-post), `POST /search` | `hits[]` with URL, host, title and snippet as `summary`. The requested total snippet budget is split across results. |
| `tools.fetch_url` | [Context](https://docs.perplexity.ai/docs/context/quickstart), `POST /v1/context` | `pages[]` with Markdown, optional HTML, truncation and per-page errors. |
| `tools.fetch_url_snippets` | [Context highlights](https://docs.perplexity.ai/docs/context/formats-and-freshness) | `results[]` with query-specific passages as `text`, or an error. |

Hydra retries model and retrieval requests up to six times on `429` responses.
Backoff starts at one second and doubles on each retry. Hydra uses the longer
of that delay and the server's retry hint, capped at two minutes, then adds
random jitter of up to one backoff interval to spread out peer retries.

Hydra gives the model an [execution guide](../src/prompts/exec.md) and, when
enabled, [retrieval examples](../src/prompts/search.md). Independent calls can
run concurrently in one cell. Each new cell has fresh JavaScript globals.
The [Code Mode host](../crates/code-mode/HOST.md) runs QuickJS in a child process.

## Budgets, peers and traces

- `--peers` includes the coordinator, `peer_0`. The default is one; the maximum
  is 32. All peers use the same model and have separate step budgets. A peer
  can send a message, wait for replies, or work while messages queue.
- `--steps` defaults to 100 model calls per peer, including compaction calls.
  After that budget, Hydra requests a final text answer with tools disabled.
  The hard ceiling permits two additional calls for compaction and finalization.
- `--context-window` defaults to 262144 and `--max-tokens` to 32768. Set both
  for your model. Hydra reserves the output cap and framing space, estimates
  growth from reported usage and new observations, and compacts at or before
  150000 estimated prompt tokens. Estimates are approximate, not a tokenizer.
  The summary returns as a synthetic tool result, not a new user instruction.
- `--deadline` limits each native task or chat turn in seconds (default 1800).
  The [Docker launcher](#docker-sandbox) also applies session-wide limits.
  Neither mode imposes a spending limit.

Each run saves `final_response.txt` when available, `result.json` for peer
outcomes, `events.jsonl` for the run journal, and `usage.json` for token
counts and logical retrieval calls. Missing provider usage is counted separately.
Counts are not invoices. Look under `trajectories/peer_N/segment-NNN.jsonl`
for conversations before and after compaction, and `artifacts/` for retained
images and shell output. [This synthetic example](../examples/solo.jsonl) shows
the core exchange without system instructions, budget notices or run IDs.

## Native CLI

To install from an existing checkout, run `cargo install --locked --path .`
from its root. To build without installing, use:

```sh
cargo build --locked --release --bin hydra
target/release/hydra run --help
target/release/hydra chat --help
```

Native execution requires `--allow-shell`. The CLI does not confine paths to
`--cwd` or isolate the host. Clearing subprocess environments alone does not
protect credentials. Use only disposable files and credentials. The native
CLI does not cap total outbound requests.

Native flags include `--cwd`, `--log-dir`, `--system-prompt-file` and
`--api-key-env` (an environment variable name, not a key). Native defaults
can also be set with `HYDRA_PROVIDER`, `HYDRA_MODEL` and `OPENAI_BASE_URL`.
Overriding a provider root does not forward the default provider credential.
Exit status is 0 for success, 3 for model policy failures, 1 for other run
failures, and 2 for CLI usage errors.

## Docker sandbox

If you don't already have an isolated environment, use the optional launcher.
It keeps API keys on the host and gives peers a fresh shared directory. You
don't need Rust or a native Hydra installation on the host.

Use Linux, Python 3.10+ and non-root access to a local Docker daemon. Build the
image once from the repository root:

```sh
git clone https://github.com/perplexityai/hydra.git
cd hydra
docker build -t hydra:local .
```

Set `PERPLEXITY_API_KEY` on the host as in the [quickstart](../README.md#run-cli).
Run these examples from the repository root. Start chat with `--interactive`
or give the launcher a single task as an argument or via stdin:

```sh
# Interactive chat
python3 scripts/sandbox.py --interactive --model perplexity/hydra-1-flash \
  --search --peers 4 --steps 12 --max-tokens 8192

# Single task
python3 scripts/sandbox.py --model perplexity/hydra-1-flash \
  --search --peers 2 --steps 12 --max-tokens 8192 --max-requests 60 \
  < examples/voyager.txt
```

The launcher prints the output directory to stderr. Look there for shared
files and under `run/` for traces. Chat uses one container and one relay per
session. The outer `--deadline` includes time at the prompt. `--max-requests`
caps requests across all turns, including retrieval and retries (default 200).

For [other providers](#other-ways-to-run-hydra), use the same provider and
model flags without `--allow-shell`. Omit `--search` to disable retrieval.
Loopback URLs refer to the host. Only the OpenRouter relay requires the
[OpenAI Python SDK](https://openrouter.ai/docs/guides/features/compatibility).
Install it on the host, not in the image:

```sh
python3 -m pip install 'openai>=2,<4'
python3 scripts/sandbox.py --provider openrouter --model "$OPENROUTER_MODEL" \
  --search --peers 2 --steps 12 --max-requests 60 < examples/team.txt
```

### Execution boundary

The [reference launcher](../scripts/sandbox.py) runs a non-root container with
a read-only root filesystem, no network interface beyond loopback, dropped
capabilities, memory and process limits, and a fresh writable output directory.
A host relay exposes only the selected completion route and, if requested,
the two retrieval routes over a Unix socket. The relay supplies credentials
outside the container, pins the model and output cap, and does not follow
redirects. Use a local Linux Docker daemon with matching host and container
UIDs. Remote daemons and remapped UIDs are not supported by this launcher.

Docker must be able to bind-mount both the working directory and Python's
temporary directory. If the daemon cannot see `/tmp`, run from a shared
filesystem and set `TMPDIR` to a private, short directory there, for example
`export TMPDIR="$(mktemp -d "$HOME/hydra.XXXXXXXX")"`.

Model-controlled code can still use the relay, spend the request budget, send
task data to the selected services, modify logs, and fill the output disk. Set
provider spending limits and use a disposable VM with disk quotas for untrusted
work. Do not run generated files on the host without review. Do not share traces
without inspecting them: they can include prompts, reasoning, source material,
tool arguments and file contents. Optional `HYDRA_BLOCKED_HOSTS` is a JSON
array of hostnames for retrieval filtering, **not** a firewall.

## Offline tests

Run these commands from the repository root. The tests use local fixtures,
not provider accounts. After installing dependencies, the tests need no
Internet access. Without the optional OpenAI SDK, the Python suite skips the
OpenRouter relay test.

```sh
cargo test --locked --workspace --all-targets
python3 -m unittest discover -s tests -v
# Optional, after building hydra:local:
HYDRA_DOCKER_TEST=1 python3 -m unittest discover -s tests -k test_container -v
```

The fixtures exercise the actual CLI, daemon, relay and tool loop. They do not
measure model quality. This repository provides the harness, not model weights,
training data or a guarantee of reproducing any particular benchmark score.

See [contributing](../CONTRIBUTING.md), [code of conduct](../CODE_OF_CONDUCT.md),
[citation metadata](../CITATION.cff), the [Apache 2.0 license](../LICENSE), and
[JavaScript engine notices](../crates/code-mode/THIRD_PARTY_NOTICES.md).
