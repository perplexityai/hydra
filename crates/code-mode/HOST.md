# Hydra Code Mode daemon

This crate owns the daemon, protocol, JavaScript surface, and Rust client.
Consumers supply a catalog of `FunctionDefinition` values and implement
`FunctionHandler::call`; authentication and side effects remain in those handlers.

## Engine and build

`rquickjs = 0.14.0` embeds QuickJS, compiling its bundled C source with the Rust
build. Cargo.lock pins the source dependencies. We own the daemon rather than
shipping a third-party host executable; we still depend on a JavaScript engine.
There is no Node runtime, binary download, generated protobuf code, or external host
protocol dependency. See [third-party notices](THIRD_PARTY_NOTICES.md); distributed executables also
print them with `--code-mode-licenses`.

```sh
cargo build --locked -p hydra-code-mode-daemon --bin hydra-code-mode-daemon
cargo test --locked -p hydra-code-mode-daemon
```

The standalone executable serves on stdin/stdout. Hydra also links this crate
and runs the daemon inside a child copy of its own binary, so the
release artifact includes everything needed for Code Mode.

## Process and protocol

`Session::start` launches the executable with `--code-mode-daemon`, an empty
environment, and inherited pipes. A versioned handshake supplies the catalog.
Messages are JSON with a four-byte big-endian length prefix, capped at 24 MiB.
A dedicated reader retains partial frames across asynchronous cancellation.
No network socket is opened. Each process owns one peer session.

The client sends execute/wait/terminate requests. The daemon returns incremental
text/image observations and callbacks; callback results resolve JavaScript
promises. Random session prefixes make cell and invocation IDs unique across
peers and process restarts. The client independently checks callback names against
the registered catalog and binds calls to their originating execution.

The daemon actor serves control requests while each cell runs on a separate
thread with its own QuickJS runtime. No state is shared between cells. Scripts
cannot access Node modules, filesystem, network, process handles, or the
protocol pipes. The engine interrupt hook can stop a
CPU-bound cell without waiting for it to yield. Heap, stack, execution time,
callbacks, timers, output, and framing have explicit limits.

Cell closure cancels outstanding function futures. Client shutdown drains callback
cancellation and reaps the daemon process. EOF at the daemon terminates its cells;
malformed/oversized protocol input fails the session. No reconnect or automatic
replay is performed. These are runtime limits, not a replacement for the outer
sandbox: function implementations still determine the agent's authority.

## Regression coverage

Tests launch the actual daemon and exercise concurrent function promises, rejection,
fresh globals, session storage isolation, unique operation IDs, timers, incremental
observations, CPU-loop termination, memory/output/storage limits, malformed frames,
and recovery after script errors. The workspace tests also exercise shell
cancellation, peer communication, and retrieval through local HTTP fixtures.
