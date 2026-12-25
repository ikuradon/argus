# syntax=docker/dockerfile:1
FROM rust:1.100.0-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
RUN cargo build --locked --release -p argus \
  && install -D target/release/argus /out/argus

FROM node:24-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates python3 \
  && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/argus /usr/local/bin/argus
COPY tools/loadtest /usr/local/bin/loadtest
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/argus"]
CMD ["--help"]

FROM runtime
COPY deploy/measure/collect.py deploy/measure/fixture.py deploy/measure/fanout.mjs deploy/measure/capacity.py /opt/measure/
