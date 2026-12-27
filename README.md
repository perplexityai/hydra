<div align="left">
  <a href="https://www.perplexity.ai">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/perplexity-logo-dark.png">
      <source media="(prefers-color-scheme: light)" srcset="assets/perplexity-logo-light.png">
      <img src="assets/perplexity-logo-light.png" width="200" alt="Perplexity">
    </picture>
  </a>
</div>

# Hydra

[Full Guide](docs/GUIDE.md) · [Hugging Face](https://huggingface.co/perplexity-ai/hydra-1-flash) · [Full Paper](https://arxiv.org/abs/2612.35149)

Hydra is a research system for one agent or a team of peers. Peers can exchange messages and share files.

https://github.com/user-attachments/assets/5bcfe8bf-7e1e-43e1-9dbb-daf77a07b5dd

## Install

Requires [Rust](https://rustup.rs/) (1.95+) on macOS or Linux.

```sh
cargo install --locked --git https://github.com/perplexityai/hydra.git hydra-harness
```

## Run CLI

Generate a [Perplexity API key](https://docs.perplexity.ai/docs/getting-started/quickstart) to enable inference and web search. Note: API calls may incur charges.

```sh
export PERPLEXITY_API_KEY=...
```

We recommend running in a [Docker sandbox](docs/GUIDE.md#docker-sandbox) or similar disposable environment.

The `--allow-shell` flag below lets agents run commands with your permissions.

### Interactive
Start the Hydra CLI in interactive mode to chat.

```sh
hydra chat --model perplexity/hydra-1-flash --peers 4 --allow-shell
```

### Command
Or, use `run` directly for a single command.

```sh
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

[Chat Commands](docs/GUIDE.md#interactive-chat) · [Other Providers](docs/GUIDE.md#other-ways-to-run-hydra) · [Full Guide](docs/GUIDE.md)

## Citation

```bibtex
@article{gudibande2026hydra,
  title={Hydra: Scaling Multi-Agent Reinforcement Learning for Research},
  author={Gudibande, Arnav and Gaiduk, Maksim and Tang, Jiayu and Tenenholtz, Mark and Dalal, Arnav and Zhang, Gavin and Franklin, Danny and Fryzel, Paul and Yarats, Denis and Wilson, Andrew Gordon},
  journal={arXiv preprint arXiv:2612.35149},
  year={2026}
}
```

## License

Hydra is licensed under the [Apache License, Version 2.0](LICENSE).

See [CONTRIBUTING.md](CONTRIBUTING.md) to report issues or open a pull request.
