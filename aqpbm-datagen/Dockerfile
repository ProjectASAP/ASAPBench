# Sends sample data for an AsapDB workload to a Prometheus Remote Write URL.
# The build context is the repository root, which may be a git URL:
#
#   docker build -f aqpbm-datagen/Dockerfile -t send-workload-data \
#     https://github.com/ProjectASAP/ASAPBench.git#main
#   docker run --rm -v ./workload.json:/workload.json:ro send-workload-data \
#     --workload /workload.json --url http://asapdb:8088/api/v1/write
FROM rust:1.100.0-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY aqpbm-datagen aqpbm-datagen
# The other crates' git dependencies are not needed, and not all are public. The
# versions stay those of Cargo.lock; `--locked` would refuse its unused entries.
RUN sed -i '/^members = \[/,/^\]/c members = ["aqpbm-datagen"]' Cargo.toml
# The image may run on another CPU than the one that builds it: this replaces
# .cargo/config.toml's target-cpu=native.
ENV RUSTFLAGS="-C target-cpu=x86-64"
RUN cargo build --release -p aqpbm-datagen --features send-workload-data \
      --bin send-workload-data

FROM debian:bookworm-slim
COPY --from=build /src/target/release/send-workload-data /usr/local/bin/
USER nobody
ENTRYPOINT ["send-workload-data"]
