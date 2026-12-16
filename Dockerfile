FROM rust:1.95.0-bookworm AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /build
COPY Cargo.toml Cargo.lock LICENSE ./
COPY crates ./crates
COPY src ./src
RUN cargo build --locked --release --bin hydra

FROM debian:bookworm-slim
# The HTTP client initializes the platform trust store even in Unix socket mode.
RUN apt-get update && apt-get install -y --no-install-recommends bash ca-certificates python3 ripgrep \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /build/target/release/hydra /usr/local/bin/hydra
COPY --from=build /build/LICENSE /build/crates/code-mode/THIRD_PARTY_NOTICES.md /usr/share/doc/hydra/
USER 65532:65532
WORKDIR /work
ENTRYPOINT ["hydra", "run"]
