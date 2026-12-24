# syntax=docker/dockerfile:1

# ---- Build stage ----------------------------------------------------------
# Dependencies are compiled once against the manifests alone, so later source
# edits only recompile the crate itself, not the dependency tree.
FROM rust:1-slim-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && echo '//! placeholder' > src/lib.rs \
    && cargo build --release --locked --bin rone \
    && rm -rf src
COPY . .
# COPY preserves the source mtimes, which can be older than the dummy build's
# fingerprint — touch the sources so Cargo rebuilds the real crate.
RUN find src -name '*.rs' -exec touch {} + \
    && cargo build --release --locked --bin rone

# ---- Runtime stage --------------------------------------------------------
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
# Non-root user with uid 1000 (a typical host user id) so a mounted config
# directory stays writable on Linux hosts.
RUN useradd --uid 1000 --create-home --home-dir /home/rone rone
ENV HOME=/home/rone
WORKDIR /app
COPY --from=builder /build/target/release/rone /usr/local/bin/rone
# Ship the bundled presets next to the binary: the last, read-only step of the
# preset search chain, so presets saved from the console (user config
# directory) take precedence over them. /app holds no presets/ on purpose.
COPY --from=builder /build/presets /usr/local/bin/presets
USER rone
# Bind address and port come from the environment (not from flags, which
# would win over it), so `-e RONE_SERVE_PORT=9000` moves the server and the
# health check together.
ENV RONE_SERVE_HOST=0.0.0.0 \
    RONE_SERVE_PORT=8123
EXPOSE 8123
HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS "http://127.0.0.1:${RONE_SERVE_PORT:-8123}/" || exit 1
ENTRYPOINT ["rone"]
CMD ["serve"]