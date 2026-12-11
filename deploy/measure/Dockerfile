# syntax=docker/dockerfile:1
FROM rust:1.100.0-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends unzip && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY spike/build/assets.json spike/build/assets.json
COPY --from=unidic /unidic.zip /tmp/unidic.zip
RUN ARGUS_UNIDIC_ARCHIVE=/tmp/unidic.zip cargo build --locked --release -p argus \
  && install -D target/release/argus /out/argus \
  && find target/release/build -path '*/lindera-unidic/NOTICE.txt' -exec cp '{}' /out/UNIDIC-NOTICE.txt \; \
  && test -s /out/UNIDIC-NOTICE.txt

FROM node:24-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates python3 \
  && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/argus /usr/local/bin/argus
COPY --from=build /out/UNIDIC-NOTICE.txt /usr/share/doc/argus/UNIDIC-NOTICE.txt
COPY tools/loadtest /usr/local/bin/loadtest
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/argus"]
CMD ["--help"]

FROM runtime
COPY deploy/measure/collect.py deploy/measure/fixture.py deploy/measure/fanout.mjs deploy/measure/capacity.py /opt/measure/
