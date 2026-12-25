FROM node:24.22.3-bookworm-slim@sha256:873f586f3794f52281bd039bf02c048a0be08fde619338f9941bad1eb6b34530 AS web
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY web/ ./
RUN npm run build

# The scorer's models (design §5, §6.5), from named build contexts, checked against
# deploy/models.sha256 (docs/operations.md §5.8):
#   --build-context laya=<convaiinnovations/laya multilingual, exported to ONNX at revision
#     ed6524f5ce8961e6b8dbd25004fa9b8ac8e80ec5: model.onnx(.data), model.int8.onnx(.data),
#     tokenizer/tokenizer.json, rl_agent_config.json>
#   --build-context ruri=<cl-nagoya/ruri-v3-130m: onnx/model.onnx, onnx/model_int8.onnx,
#     source/tokenizer.json>
FROM debian:trixie-slim AS models
COPY deploy/models.sha256 /models.sha256
COPY --from=laya --chmod=0644 model.onnx model.onnx.data model.int8.onnx model.int8.onnx.data rl_agent_config.json /models/laya/
COPY --from=laya --chmod=0644 tokenizer/tokenizer.json /models/laya/tokenizer/
COPY --from=ruri --chmod=0644 onnx/model.onnx onnx/model_int8.onnx source/tokenizer.json /models/ruri/
RUN cd /models && sha256sum -c --quiet /models.sha256 && chmod 0755 /models /models/laya /models/laya/tokenizer /models/ruri

FROM rust:1.100.0-trixie AS builder
WORKDIR /build
# ONNX Runtime 1.31.0 (pyke's static build for ort 2.0.0-rc.15), linked into argus: ort-sys takes it
# from its cache and never downloads (--build-context ort=<directory with libonnxruntime.a>).
# That library needs glibc 2.38 and libstdc++ of GCC 13 or later, hence trixie for builder and runtime.
ARG ORT_CACHE=/root/.cache/ort.pyke.io/dfbin/x86_64-unknown-linux-gnu/02aac0d3b4927026292088986d7a377c657c88761b1c068be217a67b35447678
COPY --from=ort libonnxruntime.a ${ORT_CACHE}/libonnxruntime.a
RUN echo "184360cecb39400bc59f98269ed179f4925bf75dd11be084604f4070edbf1493  ${ORT_CACHE}/libonnxruntime.a" | sha256sum -c --quiet
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ crates/
COPY --from=web /web/dist web/dist
ENV ARGUS_REQUIRE_WEB=1
RUN cargo build --locked --release -p argus \
  && install -D target/release/argus /out/argus

FROM debian:trixie-slim
# The models first: a release that changes only the binary reuses their 3 GB layer.
COPY --from=models /models /usr/share/argus/models
# The scorer's volume (deploy/compose.yaml `scorer-state`): a new named volume takes this owner.
RUN install -d -o 23101 -g 23101 -m 0700 /var/lib/argus-scorer
COPY --from=builder /out/argus /usr/local/bin/argus
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/argus"]
CMD ["--help"]
