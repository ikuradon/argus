FROM node:24.22.3-bookworm-slim@sha256:873f586f3794f52281bd039bf02c048a0be08fde619338f9941bad1eb6b34530 AS web
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY web/ ./
RUN npm run build

FROM rust:1.100.0-bookworm AS builder
WORKDIR /build
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates curl unzip \
  && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY spike/build/assets.json spike/build/assets.json
COPY --from=web /web/dist web/dist
ENV ARGUS_REQUIRE_WEB=1
RUN cargo build --locked --release -p argus \
  && install -D target/release/argus /out/argus \
  && find target/release/build -path '*/lindera-unidic/NOTICE.txt' -exec cp '{}' /out/UNIDIC-NOTICE.txt \; \
  && test -s /out/UNIDIC-NOTICE.txt

FROM debian:bookworm-slim
COPY --from=builder /out/argus /usr/local/bin/argus
COPY --from=builder /out/UNIDIC-NOTICE.txt /usr/share/doc/argus/UNIDIC-NOTICE.txt
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/argus"]
CMD ["--help"]
