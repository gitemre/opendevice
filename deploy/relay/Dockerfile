# Multi-stage build for the zero-knowledge E2EE `farm-relay` server.
# Build from repository root:
#   docker build -f deploy/relay/Dockerfile -t opendevice-relay .

FROM rust:1.99.1-bookworm AS builder
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p farm-relay

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -r -u 10001 farmrelay
COPY --from=builder /src/target/release/farm-relay /usr/local/bin/farm-relay
USER farmrelay
ENV LDF_BIND=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/farm-relay"]
