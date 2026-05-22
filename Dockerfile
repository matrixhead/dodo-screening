# Shared multi-stage Dockerfile. Build with --build-arg BIN=api or BIN=mock-psp.
FROM rust:1.93-slim-bookworm AS builder
ARG BIN
WORKDIR /app
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config \
 && rm -rf /var/lib/apt/lists/*
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --bin "$BIN" \
 && cp "target/release/$BIN" /out

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -r -u 10001 -s /usr/sbin/nologin app
COPY --from=builder /out /usr/local/bin/app
USER app
ENTRYPOINT ["/usr/local/bin/app"]
