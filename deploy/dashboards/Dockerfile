# OpenSearch Dashboards for Argus (the operator's private view, docs/operations.md §10). Build from this directory:
#   docker build -t argus-dashboards:dev deploy/dashboards
# There is no Dashboards 3.10.1: 3.10.0 is the release for OpenSearch 3.10.x (Dashboards refuses only another
# major version or an OpenSearch of an older minor version). Move it together with deploy/opensearch.
FROM opensearchproject/opensearch-dashboards:3.10.0@sha256:e4370aec7ab2eef7b99678101d0fa0c686669f3d85817bfefc97f5822ac05393

# Of the bundled plugins only the login (security) stays. Each other one needs an OpenSearch plugin that
# deploy/opensearch removes (alerting, ML, SQL, reports, ...), or calls a map or AI service. The core plugins stay.
RUN set -eu; \
  cd /usr/share/opensearch-dashboards; \
  for plugin in $(bin/opensearch-dashboards-plugin list | sed -n 's/@.*//p' | grep -vx securityDashboards); do \
    bin/opensearch-dashboards-plugin remove "$plugin"; \
  done; \
  # Nothing else may stay behind silently.
  test "$(ls plugins)" = securityDashboards; \
  mkdir gate

COPY --chmod=0644 opensearch_dashboards.yml config/opensearch_dashboards.yml
# The gate between Dashboards and OpenSearch runs from the same image, with its Node.
COPY --chmod=0644 rules.mjs gate.mjs gate/
