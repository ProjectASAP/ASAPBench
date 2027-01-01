# Sends sample data for an AsapDB workload to a Prometheus Remote Write URL.
# The build context is the repository root, which may be a git URL:
#
#   docker build -f aqpbm-datagen/Dockerfile -t send-workload-data \
#     https://github.com/ProjectASAP/ASAPBench.git#main
#   docker run --rm -v ./workload.json:/workload.json:ro send-workload-data \
#     --workload /workload.json --url http://asapdb:8088/api/v1/write
FROM rust:1.100.0-slim-bookworm@sha256:bb875b0f8ce726053e259034848c471840e96bfe591fd52556178ae9a05e6126 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY aqpbm-datagen aqpbm-datagen
# The other crates' git dependencies are not needed, and not all are public. The
# versions stay those of Cargo.lock; `--locked` would refuse its unused entries.
RUN sed -i '/^members = \[/,/^\]/c members = ["aqpbm-datagen"]' Cargo.toml
# The image may run on another CPU than the one that builds it: this replaces
# .cargo/config.toml's target-cpu=native. `generic` exists on x86-64 and on ARM.
ENV RUSTFLAGS="-C target-cpu=generic"
RUN cargo build --release -p aqpbm-datagen --features send-workload-data \
      --bin send-workload-data

FROM debian:bookworm-20261218-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
COPY --from=build /src/target/release/send-workload-data /usr/local/bin/
USER nobody
ENTRYPOINT ["send-workload-data"]
