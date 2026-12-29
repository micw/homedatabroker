FROM rust:1-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY crates/ crates/
COPY src/ src/
RUN cargo build --locked --release --package homedatabroker --bin homedatabroker

FROM debian:bookworm-slim
ENV TZ=Europe/Berlin
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /build/target/release/homedatabroker /app/homedatabroker
USER 10001:10001
ENTRYPOINT ["/app/homedatabroker"]
CMD ["run", "--config", "/app/config.yaml"]
