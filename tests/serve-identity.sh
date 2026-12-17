#!/usr/bin/env bash
# deploy/compose.yaml: who the Argus services run as and where serve can be reached. The static part
# reads `docker compose config` (no daemon needed): every Argus service runs unprivileged (its own
# user, no capability, no_new_privs, read-only root, nothing published), and serve sits on exactly
# backend, edge, search, metrics and upstream with fixed addresses where it listens and on upstream
# (the relay behind the entrance joins that network by name). The live part starts a
# container with serve's own user and security options from that output and checks what the process
# gets: UID 23102, no capability in any set, NoNewPrivs 1. Needs Docker for the live part.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-serve-identity.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

if ! command -v docker >/dev/null; then
  if [[ ${ARGUS_ALLOW_SKIP:-0} == 1 ]]; then
    printf '%s\n' 'SKIP: docker CLI unavailable'
    exit 0
  fi
  printf '%s\n' 'ERROR: docker CLI unavailable (set ARGUS_ALLOW_SKIP=1 to skip)' >&2
  exit 1
fi
env -i PATH="$PATH" HOME="${HOME:-/tmp}" \
  ARGUS_IMAGE=argus:test ARGUS_BACKUP_DIR=/nonexistent ARGUS_RESOLVER_IP=192.0.2.53 \
  ARGUS_NIP05_DENY_CIDRS='' ARGUS_BACKEND_NETWORK=backend-test \
  docker compose -f "$root/deploy/compose.yaml" --profile search --profile night --profile migrate \
  config --format json >"$work/config.json"

python3 -I - "$work/config.json" "$root/deploy/argus.toml" >"$work/serve-run-args" <<'EOF'
import ipaddress
import json
import sys
import tomllib

config = json.load(open(sys.argv[1]))
toml = tomllib.load(open(sys.argv[2], "rb"))
services = config["services"]
failures = []


def check(condition, message):
    if not condition:
        failures.append(message)


for name in ("ingest", "serve", "events-migrate", "backfill"):
    service = services[name]
    check(service.get("cap_drop") == ["ALL"], f"{name}: cap_drop is {service.get('cap_drop')}")
    check(not service.get("cap_add"), f"{name}: cap_add {service.get('cap_add')}")
    check("no-new-privileges:true" in service.get("security_opt", []), f"{name}: no no_new_privs")
    check(service.get("read_only") is True, f"{name}: root is not read-only")
    check(not service.get("privileged"), f"{name}: privileged")
    check(not service.get("ports"), f"{name}: publishes {service.get('ports')}")
    user = service.get("user", "")
    uid, _, gid = user.partition(":")
    check(uid.isdigit() and gid.isdigit() and int(uid) > 0 and int(gid) > 0, f"{name}: user {user!r}")
    for key in ("group_add", "pid", "network_mode", "devices", "userns_mode", "cgroup_parent"):
        # The one-shot conversion has no network at all.
        if key == "network_mode" and name == "events-migrate" and service.get(key) == "none":
            continue
        check(not service.get(key), f"{name}: {key} {service.get(key)!r}")
    for volume in service.get("volumes", []):
        check("docker.sock" not in (volume.get("source") or ""), f"{name}: mounts {volume.get('source')}")

serve = services["serve"]
check(serve.get("user") == "23102:23102", f"serve: user {serve.get('user')!r}")
check(not serve.get("entrypoint"), f"serve: entrypoint {serve.get('entrypoint')}")
networks = serve.get("networks", {})
check(
    sorted(networks) == ["backend", "edge", "metrics", "search", "upstream"],
    f"serve: networks {sorted(networks)}",
)
for name in ("backend", "metrics", "upstream"):
    check((networks.get(name) or {}).get("ipv4_address"), f"serve: no fixed address on {name}")
check(
    serve.get("sysctls") == {"net.ipv6.conf.all.disable_ipv6": "1", "net.ipv6.conf.default.disable_ipv6": "1"},
    f"serve: sysctls {serve.get('sysctls')}",
)
targets = sorted(volume["target"] for volume in serve.get("volumes", []))
check(
    targets == ["/etc/argus.toml", "/etc/resolv.conf"],
    f"serve: volumes {targets}",
)
check(
    all(volume.get("read_only") for volume in serve.get("volumes", [])),
    "serve: a writable volume",
)
# The listeners of the shipped argus.toml: public ones on the backend address only, metrics on
# the metrics address only (serve refuses wildcards there itself).
backend = networks["backend"]["ipv4_address"]
metrics = networks["metrics"]["ipv4_address"]
listeners = toml["serve"]
for key in ("listen", "ws_listen"):
    check(listeners[key].rpartition(":")[0] == backend, f"argus.toml: {key} {listeners[key]} not on {backend}")
check(
    listeners["metrics_listen"].rpartition(":")[0] == metrics,
    f"argus.toml: metrics_listen {listeners['metrics_listen']} not on {metrics}",
)
check(config["networks"]["metrics"].get("internal") is True, "metrics network is not internal")
check(config["networks"]["search"].get("internal") is True, "search network is not internal")
# The entrance's network: internal, no host address, a fixed name for the relay's compose, and no
# other Argus service on it.
upstream = config["networks"]["upstream"]
check(upstream.get("internal") is True, "upstream network is not internal")
check(
    (upstream.get("driver_opts") or {}).get("com.docker.network.bridge.gateway_mode_ipv4") == "isolated",
    "upstream network is not isolated from the host",
)
check(upstream.get("name") == "argus_upstream", f"upstream network name {upstream.get('name')!r}")
check(not upstream.get("external"), "upstream network is external")
subnets = [entry["subnet"] for entry in (upstream.get("ipam") or {}).get("config", [])]
check(len(subnets) == 1, f"upstream network subnets {subnets}")
serve_upstream = (networks.get("upstream") or {}).get("ipv4_address")
# The relay joins at 10.88.4.2 (the example in deploy/compose.yaml); serve must not take that address.
check(serve_upstream != "10.88.4.2", "serve: on the relay's upstream address")
# Read-only unless .env sets the relay's URL.
check((serve.get("environment") or {}).get("ARGUS_UPSTREAM_URL") == "", "serve: ARGUS_UPSTREAM_URL is not empty by default")
if len(subnets) == 1 and serve_upstream:
    subnet = ipaddress.ip_network(subnets[0])
    check(ipaddress.ip_address(serve_upstream) in subnet, f"serve: upstream address outside {subnet}")
    for other in ("search", "metrics"):
        for entry in (config["networks"][other].get("ipam") or {}).get("config", []):
            check(not subnet.overlaps(ipaddress.ip_network(entry["subnet"])), f"upstream overlaps {other}")
for name, service in services.items():
    if name != "serve":
        check("upstream" not in (service.get("networks") or {}), f"{name}: on the upstream network")

if failures:
    for failure in failures:
        print(f"FAIL: {failure}", file=sys.stderr)
    sys.exit(1)
# serve's user and security options, for the live check.
args = ["--user", serve["user"], "--read-only"]
args += [f"--cap-drop={cap}" for cap in serve["cap_drop"]]
args += [f"--security-opt={option}" for option in serve["security_opt"]]
print("\n".join(args))
EOF
printf '%s\n' 'ok: compose: every Argus service unprivileged, serve on its five networks only'

if ! command -v docker >/dev/null || ! docker info >/dev/null 2>&1; then
  if [[ ${ARGUS_ALLOW_SKIP:-0} == 1 ]]; then
    printf '%s\n' 'SKIP: live identity check (Docker daemon unavailable)'
    exit 0
  fi
  printf '%s\n' 'ERROR: Docker daemon unavailable (set ARGUS_ALLOW_SKIP=1 to skip)' >&2
  exit 1
fi
mapfile -t run_args <"$work/serve-run-args"
status=$(docker run --rm --network none "${run_args[@]}" --entrypoint /bin/sh debian:bookworm-slim \
  -c 'id -u; id -g; grep -E "^(CapInh|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs):" /proc/self/status | tr -d "\t"')
failures=0
for line in 23102 23102 CapInh:0000000000000000 CapPrm:0000000000000000 CapEff:0000000000000000 \
  CapBnd:0000000000000000 CapAmb:0000000000000000 NoNewPrivs:1; do
  if ! grep -qxF -- "$line" <<<"$status"; then
    printf 'FAIL: expected %s in: %s\n' "$line" "$(tr '\n' ' ' <<<"$status")" >&2
    failures=$((failures + 1))
  fi
done
((failures == 0)) || exit 1
printf '%s\n' 'ok: serve runs as 23102 with no capability and no_new_privs'
