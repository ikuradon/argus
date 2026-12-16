# OpenSearch for Argus (single node, internal network only). Build from this directory:
#   docker build -t argus-opensearch:dev deploy/opensearch
# Every download is pinned: the base image by digest, the plugin zip and the dictionary by sha256.
# analysis-icu is an official plugin whose checksum `opensearch-plugin` verifies itself.
FROM opensearchproject/opensearch:3.5.0@sha256:dbb01641baadae5104e18acd888bf05e8fdd9af3567fd30624a76ba3e5a31dec

# Only the two analysis plugins stay (percolation is a module): each of the others costs heap,
# metaspace or background jobs, and some store data (Query Insights keeps the text of searches,
# which must not be stored). Listed dependents first, the order `opensearch-plugin remove` needs.
ARG UNUSED_PLUGINS="opensearch-skills opensearch-neural-search opensearch-knn opensearch-ml \
  opensearch-security-analytics opensearch-alerting opensearch-anomaly-detection \
  opensearch-reports-scheduler opensearch-sql opensearch-search-relevance opensearch-geospatial \
  opensearch-index-management opensearch-job-scheduler opensearch-notifications \
  opensearch-notifications-core opensearch-flow-framework opensearch-security \
  opensearch-asynchronous-search opensearch-cross-cluster-replication opensearch-custom-codecs \
  opensearch-ltr opensearch-observability opensearch-performance-analyzer \
  opensearch-system-templates opensearch-ubi query-insights"

ARG SUDACHI_PLUGIN_URL=https://github.com/WorksApplications/elasticsearch-sudachi/releases/download/v3.6.0/opensearch-3.5.0-analysis-sudachi-3.6.0.zip
ARG SUDACHI_PLUGIN_SHA256=5ad76f62145c3725614233b97f613c5d2930523ab3f75696cfc37176feea559d
ARG SUDACHI_DICT_URL=https://d2ej7fkh96fzlu.cloudfront.net/sudachidict/sudachi-dictionary-20260723-core.zip
ARG SUDACHI_DICT_SHA256=b6e835f63440f97474c2da45d80950f73746e632e40bbfc168b4041729135e1f

RUN set -eu; \
  dir=$(mktemp -d); cd "$dir"; \
  curl -fsSL --retry 3 -o sudachi.zip "$SUDACHI_PLUGIN_URL"; \
  curl -fsSL --retry 3 -o dict.zip "$SUDACHI_DICT_URL"; \
  printf '%s  %s\n' "$SUDACHI_PLUGIN_SHA256" sudachi.zip "$SUDACHI_DICT_SHA256" dict.zip \
    | sha256sum -c -; \
  /usr/share/opensearch/bin/opensearch-plugin install --batch "file://$dir/sudachi.zip"; \
  /usr/share/opensearch/bin/opensearch-plugin install --batch analysis-icu; \
  for plugin in $UNUSED_PLUGINS; do \
    /usr/share/opensearch/bin/opensearch-plugin remove "$plugin"; \
  done; \
  # A base image with another plugin set must fail here, not keep it silently.
  test "$(/usr/share/opensearch/bin/opensearch-plugin list | sort | tr '\n' ' ')" \
    = "analysis-icu analysis-sudachi "; \
  /usr/share/opensearch/jdk/bin/jar -xf dict.zip; \
  install -d /usr/share/opensearch/config/sudachi /usr/share/opensearch/sudachi-licenses; \
  install -m 0644 sudachi-dictionary-*/system_core.dic /usr/share/opensearch/config/sudachi/; \
  install -m 0644 sudachi-dictionary-*/LEGAL sudachi-dictionary-*/LICENSE-2.0.txt \
    /usr/share/opensearch/sudachi-licenses/; \
  cd /; rm -rf "$dir"

COPY --chmod=0644 opensearch.yml /usr/share/opensearch/config/opensearch.yml
