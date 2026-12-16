# Hydra

[Full guide](docs/GUIDE.md)

Hydra is a research CLI for one agent or a team of peers. Peers exchange messages and share files.

https://github.com/user-attachments/assets/5bcfe8bf-7e1e-43e1-9dbb-daf77a07b5dd

## Install

On Linux, use Rust 1.95, a C compiler, CMake and Bash.

```sh
cargo install --locked --git https://github.com/perplexityai/hydra.git hydra-harness
```

## Run

One [Perplexity API key](https://docs.perplexity.ai/docs/getting-started/quickstart) enables inference and web search. API calls may incur charges.

```sh
export PERPLEXITY_API_KEY=...
```

> `--allow-shell` lets agents run commands with your permissions. Use a disposable environment or the [Docker sandbox](docs/GUIDE.md#docker-sandbox).

```sh
# Interactive chat · split view
hydra chat --model perplexity/hydra-1-flash --peers 4 --allow-shell
```

```sh
# Single task
hydra run --model perplexity/hydra-1-flash --peers 4 --allow-shell \
  "Compare the Voyager 1, Voyager 2 and New Horizons launches. Assign one mission per worker and verify the dates with NASA."
```

| Flag | Meaning |
| --- | --- |
| `--model` | Model ID |
| `--peers` | Includes coordinator |
| `--light` | Use a light background in split view (default: dark) |
| `--plain` | Disable split view |
| `--allow-shell` | Allow local commands |
| `--steps` | Steps per peer |
| `--max-tokens` | Tokens per response |
| `--no-search` | Disable web search |

[Chat commands](docs/GUIDE.md#interactive-chat) · [Other providers](docs/GUIDE.md#other-ways-to-run-hydra) · [Full guide](docs/GUIDE.md)
