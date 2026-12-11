FROM alpine:3.18.3 AS lmdb-probe
RUN apk add --no-cache build-base lmdb-dev
COPY lmdb-probe.c /src/lmdb-probe.c
RUN cc -Wall -Wextra -Werror -O2 -fPIC -shared -o /argus-lmdb.so /src/lmdb-probe.c -ldl -llmdb

FROM argus-spike-strfry:4cd3cf6
RUN apk add --no-cache lmdb-tools=0.9.31-r0
COPY --from=lmdb-probe /argus-lmdb.so /usr/local/lib/argus-lmdb.so
