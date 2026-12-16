#!/usr/bin/env bash
# deploy/serve-firewall.sh against iptables 1.8.7 with the nf_tables backend (Ubuntu 22.04),
# in a throwaway container with its own network namespace. Applies twice
# (the systemd restart path), checks the rule set is identical and each jump appears once at the
# top of its parent, then removes twice. Unrelated rules must survive every step.
set -euo pipefail
if ! command -v docker >/dev/null || ! docker info >/dev/null 2>&1; then
  if [[ ${ARGUS_ALLOW_SKIP:-0} == 1 ]]; then
    printf '%s\n' 'SKIP: Docker daemon unavailable'
    exit 0
  fi
  printf '%s\n' 'ERROR: Docker daemon unavailable (set ARGUS_ALLOW_SKIP=1 to skip)' >&2
  exit 1
fi

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
image=argus-test-iptables-nft:jammy-1
if ! docker image inspect "$image" >/dev/null 2>&1; then
  docker build -q -t "$image" - >/dev/null <<'EOF'
FROM ubuntu:22.04
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends iptables >/dev/null \
 && rm -rf /var/lib/apt/lists/*
EOF
fi

docker run --rm -i --network none --cap-drop ALL --cap-add NET_ADMIN --cap-add NET_RAW \
  --mount "type=bind,src=$root/deploy/serve-firewall.sh,dst=/fw/serve-firewall.sh,readonly" \
  "$image" bash -euo pipefail <<'EOF'
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
iptables -V | grep -q 'nf_tables' || fail "iptables backend is not nf_tables: $(iptables -V)"

# The script checks this sysctl; the test namespace has no br_netfilter, so stub it.
mkdir -p /stub
printf '%s\n' '#!/bin/sh' '[ "$*" = "-n net.bridge.bridge-nf-call-iptables" ] && echo 1' >/stub/sysctl
chmod 0755 /stub/sysctl
export PATH=/stub:$PATH

export ARGUS_SERVE_EDGE_IP=10.88.1.3 ARGUS_SERVE_BACKEND_IP=10.88.0.3
export ARGUS_TRAEFIK_BACKEND_IP=10.88.0.2 ARGUS_RESOLVER_IP=10.88.1.1
export ARGUS_EDGE_BRIDGE=br-argus-edge ARGUS_BACKEND_BRIDGE=br-argus-back
export ARGUS_LOCAL_DENY_CIDRS='198.51.100.128/25 192.0.2.0/24'

# Docker's chain and unrelated rules that must stay untouched.
iptables -N DOCKER-USER
iptables -A DOCKER-USER -j RETURN
iptables -A INPUT -s 192.0.2.10 -j ACCEPT
iptables -A OUTPUT -d 192.0.2.10 -j ACCEPT
unrelated() { iptables -S | grep -v -e ARGUS-SERVE -e argus-s3r-managed; }
before=$(unrelated)

check_jumps() {
  local parent chain
  for pair in DOCKER-USER:ARGUS-SERVE-FWD INPUT:ARGUS-SERVE-IN OUTPUT:ARGUS-SERVE-OUT; do
    parent=${pair%%:*} chain=${pair#*:}
    [[ $(iptables -S "$parent" | grep -c -- "-j $chain\$") == 1 ]] || fail "$parent: jump to $chain not exactly once"
    [[ $(iptables -S "$parent" | sed -n 2p) == *"-j $chain" ]] || fail "$parent: jump to $chain not first"
  done
}

bash /fw/serve-firewall.sh apply || fail 'first apply'
first=$(iptables -S)
check_jumps
[[ $(iptables -S ARGUS-SERVE-FWD | wc -l) -gt 40 ]] || fail 'ARGUS-SERVE-FWD looks empty'

bash /fw/serve-firewall.sh apply || fail 'second apply'
[[ $(iptables -S) == "$first" ]] || fail 'second apply changed the rule set'
check_jumps

# Something else inserted above our jump (as Docker does on restart): apply puts ours back on top.
iptables -I INPUT 1 -s 192.0.2.11 -j ACCEPT
bash /fw/serve-firewall.sh apply || fail 'third apply'
check_jumps
iptables -D INPUT -s 192.0.2.11 -j ACCEPT
[[ $(iptables -S) == "$first" ]] || fail 'third apply left a different rule set'
[[ $(unrelated) == "$before" ]] || fail 'apply changed unrelated rules'

bash /fw/serve-firewall.sh remove || fail 'first remove'
iptables -S | grep -q -e ARGUS-SERVE -e argus-s3r-managed && fail 'remove left Argus rules'
[[ $(iptables -S) == "$before" ]] || fail 'remove changed unrelated rules'
bash /fw/serve-firewall.sh remove || fail 'second remove'
[[ $(iptables -S) == "$before" ]] || fail 'second remove changed rules'
printf '%s\n' 'PASS: serve-firewall.sh apply x3 and remove x2 on iptables-nft 1.8.7'
EOF
