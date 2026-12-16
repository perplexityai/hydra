# Contributing to Hydra

Start with a small, reproducible example. For an inference issue, include the
provider mode, the tool or finish reason involved and a synthetic request and
response. Do not upload real run directories, credentials or private documents.
For problems involving sensitive data, use a private reporting channel rather
than a public issue.

## Development

Use Linux with Rust 1.95, a C toolchain, CMake, Bash and Python 3.10+. The
workspace includes the CLI and its QuickJS daemon. Run these from the root:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
python3 -m unittest discover -s tests -v
```

For launcher changes, build the image and run the container tests described
in the [guide](docs/GUIDE.md#offline-tests). The tests use local HTTP fixtures
and synthetic tasks. Keep them independent of credentials and paid APIs.

## Pull requests

Describe the observable change, why it matters and how you tested it. Keep
unrelated formatting and dependency updates separate. When changing provider
behavior, add a fixture covering the request and the next conversation turn.
When changing a tool, update its schema, prompt examples and failure cases.
Call out changes to data sharing, budgets or execution privileges explicitly.

Contributions must be yours to submit under the [project license](LICENSE).
Complete any contributor agreement requested by the maintainers before merge.
Follow the [code of conduct](CODE_OF_CONDUCT.md) in all project spaces.
