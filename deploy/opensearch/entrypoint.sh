#!/bin/bash
# A new certificate for the transport layer at every start (opensearch.yml), then the entrypoint of the official image.
set -euo pipefail
if [[ ${DISABLE_SECURITY_PLUGIN:-} != true ]]; then
  store=/usr/share/opensearch/config/transport.p12
  rm -f "$store"
  key() { /usr/share/opensearch/jdk/bin/keytool "$@" -storetype PKCS12 -keystore "$store" -storepass changeit 2>/dev/null; }
  umask 077
  key -genkeypair -alias node -keyalg EC -groupname secp256r1 -dname CN=argus-search-1 -validity 36500
  # The only certificate it trusts is its own.
  key -exportcert -alias node | key -importcert -noprompt -alias trusted
  umask 022
fi
exec /usr/share/opensearch/opensearch-docker-entrypoint.sh "$@"
