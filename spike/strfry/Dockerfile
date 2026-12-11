FROM alpine:3.18.3 AS build
RUN apk --no-cache add linux-headers git g++ make perl pkgconfig libtool ca-certificates libressl-dev zlib-dev lmdb-dev flatbuffers-dev libsecp256k1-dev zstd-dev
WORKDIR /build
COPY . .
RUN make -j4 OPT=-O2

FROM alpine:3.18.3
RUN apk --no-cache add lmdb flatbuffers libsecp256k1 libb2 zstd libressl
WORKDIR /app
COPY --from=build /build/strfry /app/strfry
ENTRYPOINT ["/app/strfry"]
