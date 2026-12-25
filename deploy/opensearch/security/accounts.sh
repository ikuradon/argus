#!/bin/sh
# Accounts.java with the libraries of the security plugin (its hash of a password, its YAML reader).
exec /usr/share/opensearch/jdk/bin/java -Xmx128m -cp '/usr/share/opensearch/plugins/opensearch-security/*:/usr/share/opensearch/lib/*' \
  /usr/share/opensearch/accounts/Accounts.java "$@"
