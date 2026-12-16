#!/bin/bash
set -euo pipefail

# Requires Docker's iptables backend and a root-owned environment file.
# Install with serve stopped. These chains belong exclusively to Argus.
parents=(DOCKER-USER INPUT OUTPUT)
chains=(ARGUS-SERVE-FWD ARGUS-SERVE-IN ARGUS-SERVE-OUT)
owner=argus-s3r-managed
operation=${1:-apply}
if [[ $# -gt 1 || ($operation != apply && $operation != remove) ]]; then
  printf '%s\n' 'usage: serve-firewall.sh [apply|remove]' >&2
  exit 2
fi

write_jump() {
  local operation=$1 parent=$2 chain=$3
  local rule="-m comment --comment $owner -j $chain"
  # Discard stdout too: iptables-nft 1.8.7 prints the matched rule on -C, and this function's
  # stdout is the iptables-restore stream.
  if iptables -w -C "$parent" -m comment --comment "$owner" -j "$chain" >/dev/null 2>&1; then
    printf '%s\n' "-D $parent $rule"
  fi
  if [[ $operation == apply ]]; then
    printf '%s\n' "-I $parent 1 $rule"
  fi
}

if [[ $operation == remove ]]; then
  {
    printf '%s\n' '*filter'
    for i in "${!chains[@]}"; do
      write_jump remove "${parents[i]}" "${chains[i]}"
      if iptables -w -S "${chains[i]}" >/dev/null 2>&1; then
        printf '%s\n' "-F ${chains[i]}" "-X ${chains[i]}"
      fi
    done
    printf '%s\n' COMMIT
  } | iptables-restore --wait --noflush
  exit
fi

: "${ARGUS_SERVE_EDGE_IP:?}" "${ARGUS_SERVE_BACKEND_IP:?}" "${ARGUS_TRAEFIK_BACKEND_IP:?}"
: "${ARGUS_RESOLVER_IP:?}" "${ARGUS_EDGE_BRIDGE:?}" "${ARGUS_BACKEND_BRIDGE:?}"
: "${ARGUS_LOCAL_DENY_CIDRS?List the organization-owned public IPv4 prefixes, or set empty if there are none}"

edge=$ARGUS_SERVE_EDGE_IP
backend=$ARGUS_SERVE_BACKEND_IP
proxy=$ARGUS_TRAEFIK_BACKEND_IP
resolver=$ARGUS_RESOLVER_IP
edge_bridge=$ARGUS_EDGE_BRIDGE
backend_bridge=$ARGUS_BACKEND_BRIDGE

[[ $(sysctl -n net.bridge.bridge-nf-call-iptables) == 1 ]]
iptables -w -S DOCKER-USER >/dev/null
read -r -a local_denied <<<"$ARGUS_LOCAL_DENY_CIDRS"
reserved=(
  0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16
  172.16.0.0/12 192.0.0.0/24 192.0.2.0/24 192.88.99.0/24 192.168.0.0/16
  198.18.0.0/15 198.51.100.0/24 203.0.113.0/24 224.0.0.0/4 240.0.0.0/4
)

rules() {
  local port
  printf '%s\n' '*filter'
  for chain in "${chains[@]}"; do
    printf '%s\n' ":$chain - [0:0]"
  done
  for chain in "${chains[@]}"; do
    printf '%s\n' "-F $chain"
  done
  # RETURN keeps the host's existing FORWARD / Docker policy in force.
  for port in 8080 8081; do
    printf '%s\n' "-A ARGUS-SERVE-FWD -i $backend_bridge -o $backend_bridge -s $proxy -d $backend -p tcp --dport $port -j RETURN"
    printf '%s\n' "-A ARGUS-SERVE-FWD -i $backend_bridge -o $backend_bridge -s $backend -d $proxy -p tcp --sport $port -m conntrack --ctstate ESTABLISHED -j RETURN"
  done
  printf '%s\n' "-A ARGUS-SERVE-FWD -s $backend -j DROP" "-A ARGUS-SERVE-FWD -d $backend -j DROP"
  for proto in udp tcp; do
    printf '%s\n' "-A ARGUS-SERVE-FWD -i $edge_bridge -s $edge -d $resolver -p $proto --dport 53 -j RETURN"
    printf '%s\n' "-A ARGUS-SERVE-FWD -o $edge_bridge -s $resolver -d $edge -p $proto --sport 53 -m conntrack --ctstate ESTABLISHED -j RETURN"
  done
  for cidr in "${reserved[@]}" "${local_denied[@]}"; do
    printf '%s\n' "-A ARGUS-SERVE-FWD -s $edge -d $cidr -j DROP"
    printf '%s\n' "-A ARGUS-SERVE-FWD -s $cidr -d $edge -j DROP"
  done
  printf '%s\n' "-A ARGUS-SERVE-FWD -i $edge_bridge -s $edge -p tcp --dport 443 -j RETURN"
  printf '%s\n' "-A ARGUS-SERVE-FWD -o $edge_bridge -d $edge -p tcp --sport 443 -m conntrack --ctstate ESTABLISHED -j RETURN"
  printf '%s\n' "-A ARGUS-SERVE-FWD -s $edge -j DROP" "-A ARGUS-SERVE-FWD -d $edge -j DROP"
  for addr in "$edge" "$backend"; do
    printf '%s\n' "-A ARGUS-SERVE-IN -s $addr -j DROP"
    printf '%s\n' "-A ARGUS-SERVE-OUT -d $addr -j DROP"
  done
  for i in "${!chains[@]}"; do
    write_jump apply "${parents[i]}" "${chains[i]}"
  done
  printf '%s\n' COMMIT
}

# Apply only these rules, in one transaction. Keep every unrelated chain intact.
rules | iptables-restore --wait --noflush
