# OpenSearch for Argus (single node, internal network only). Build from this directory:
#   docker build -t argus-opensearch:dev deploy/opensearch
# Every input is pinned: the images by digest, the plugin source by commit, the plugin zip and the
# dictionary by sha256. analysis-icu is an official plugin whose checksum `opensearch-plugin` verifies itself.

# analysis-sudachi has no release for OpenSearch 3.10.1, so it is built from a fork whose branch
# opensearch-3.10.1 is upstream pull request #252 unchanged (OpenSearch 3.6+ support). Archive timestamps
# and order are fixed, so repeated clean builds give the same zip, and its sha256 is checked: a changed
# Gradle dependency stops the build until the zip is verified and re-pinned. Upstream's Spotless ratchets
# against origin/develop; the build points that ref at the pinned commit. OPENSEARCH_VERSION and the
# final base image move together.
FROM eclipse-temurin:21-jdk@sha256:a23dfdaf46f0fed2a5332565fe504fc02cfe0149ca68f6a58722ab96020cf68d AS sudachi
ARG OPENSEARCH_VERSION=3.10.1
ARG SUDACHI_SRC_REPO=https://github.com/ikuradon/elasticsearch-sudachi
ARG SUDACHI_SRC_COMMIT=cfc8c80a272450f7e1878199615130587b1dc493
ARG SUDACHI_PLUGIN_SHA256=b4e3a551025baaacee03b4bc314837a987037d251de32bdfce77eaf5fc2ac6a9
RUN set -eu; \
  apt-get update -qq; apt-get install -y -qq --no-install-recommends git >/dev/null; \
  rm -rf /var/lib/apt/lists/*; \
  useradd -m -u 2000 build; install -d -o build /src /out
USER build
WORKDIR /src
RUN set -eu; \
  git init -q .; git remote add origin "$SUDACHI_SRC_REPO"; \
  git fetch -q --depth 1 origin "$SUDACHI_SRC_COMMIT"; git checkout -q FETCH_HEAD; \
  test "$(git rev-parse HEAD)" = "$SUDACHI_SRC_COMMIT"; \
  git update-ref refs/remotes/origin/develop HEAD; \
  mkdir -p ~/.gradle/init.d; \
  printf '%s\n' 'allprojects { tasks.withType(AbstractArchiveTask).configureEach { preserveFileTimestamps = false; reproducibleFileOrder = true } }' \
    > ~/.gradle/init.d/reproducible.gradle; \
  ./gradlew --no-daemon -q -PengineVersion="os:$OPENSEARCH_VERSION" :distZip; \
  cp build/distributions/opensearch-"$OPENSEARCH_VERSION"-analysis-sudachi-*.zip /out/sudachi.zip; \
  printf '%s  %s\n' "$SUDACHI_PLUGIN_SHA256" /out/sudachi.zip | sha256sum -c -

FROM opensearchproject/opensearch:3.10.1@sha256:e4376b22e50c281676aba06a35eefcb28c6481d956ac751c71f2a4551eb4a108

# The two analysis plugins and k-NN (semantic search) stay (percolation is a module): each of the
# others costs heap, metaspace or background jobs, and some store data (Query Insights keeps the text of searches,
# which must not be stored). Listed dependents first, the order `opensearch-plugin remove` needs.
ARG UNUSED_PLUGINS="opensearch-skills opensearch-neural-search opensearch-ml \
  opensearch-security-analytics opensearch-alerting opensearch-anomaly-detection \
  opensearch-reports-scheduler opensearch-sql opensearch-search-relevance opensearch-geospatial \
  opensearch-index-management opensearch-job-scheduler opensearch-notifications \
  opensearch-notifications-core opensearch-flow-framework \
  opensearch-asynchronous-search opensearch-cross-cluster-replication opensearch-custom-codecs \
  opensearch-ltr opensearch-observability opensearch-performance-analyzer \
  opensearch-system-templates opensearch-ubi query-insights"

ARG SUDACHI_DICT_URL=https://d2ej7fkh96fzlu.cloudfront.net/sudachidict/sudachi-dictionary-20260723-core.zip
ARG SUDACHI_DICT_SHA256=b6e835f63440f97474c2da45d80950f73746e632e40bbfc168b4041729135e1f

COPY --from=sudachi --chown=1000:1000 /out/sudachi.zip /tmp/sudachi.zip
RUN set -eu; \
  dir=$(mktemp -d); cd "$dir"; mv /tmp/sudachi.zip .; \
  curl -fsSL --retry 3 -o dict.zip "$SUDACHI_DICT_URL"; \
  printf '%s  %s\n' "$SUDACHI_DICT_SHA256" dict.zip | sha256sum -c -; \
  /usr/share/opensearch/bin/opensearch-plugin install --batch "file://$dir/sudachi.zip"; \
  /usr/share/opensearch/bin/opensearch-plugin install --batch analysis-icu; \
  for plugin in $UNUSED_PLUGINS; do \
    /usr/share/opensearch/bin/opensearch-plugin remove "$plugin"; \
  done; \
  # A base image with another plugin set must fail here, not keep it silently.
  test "$(/usr/share/opensearch/bin/opensearch-plugin list | sort | tr '\n' ' ')" \
    = "analysis-icu analysis-sudachi opensearch-knn opensearch-security "; \
  /usr/share/opensearch/jdk/bin/jar -xf dict.zip; \
  install -d /usr/share/opensearch/config/sudachi /usr/share/opensearch/sudachi-licenses; \
  install -m 0644 sudachi-dictionary-*/system_core.dic /usr/share/opensearch/config/sudachi/; \
  install -m 0644 sudachi-dictionary-*/LEGAL sudachi-dictionary-*/LICENSE-2.0.txt \
    /usr/share/opensearch/sudachi-licenses/; \
  cd /; rm -rf "$dir"

COPY --chmod=0644 opensearch.yml /usr/share/opensearch/config/opensearch.yml

# The security plugin (docs/operations.md §11), without the demo users and certificates of the official image. The three
# files that differ from host to host (users, mappings, login) are made by accounts.sh (the service opensearch-accounts)
# and mounted; without them OpenSearch answers nobody. A test without accounts sets DISABLE_SECURITY_PLUGIN=true.
RUN rm -rf /usr/share/opensearch/config/opensearch-security && \
  install -d /usr/share/opensearch/config/opensearch-security /usr/share/opensearch/accounts
COPY --chmod=0644 security/roles.yml security/audit.yml security/action_groups.yml security/tenants.yml \
  security/nodes_dn.yml security/allowlist.yml /usr/share/opensearch/config/opensearch-security/
COPY --chmod=0644 security/Accounts.java security/config.yml security/roles_mapping.yml /usr/share/opensearch/accounts/
COPY --chmod=0755 security/accounts.sh /usr/share/opensearch/accounts/
COPY --chmod=0755 entrypoint.sh /usr/share/opensearch/argus-entrypoint.sh
ENV DISABLE_INSTALL_DEMO_CONFIG=true
ENTRYPOINT ["/usr/share/opensearch/argus-entrypoint.sh"]
CMD ["opensearch"]
