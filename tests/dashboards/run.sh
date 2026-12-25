#!/usr/bin/env bash
# OpenSearch with accounts, Dashboards with its OpenID Connect login and its gate, of deploy/compose.yaml: disposable, with
# synthetic events, a false OpenID provider and a reverse proxy with the routes of the labels.
# roles.mjs: each account of OpenSearch does its work and nothing beyond. live.mjs: nothing that goes through Dashboards
# changes the events, while the saved objects work, also after a migration to a new index. sso.mjs: only a user in the allowed group gets in.
# Needs the images argus-opensearch and argus-dashboards (deploy/opensearch, deploy/dashboards). About five minutes.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
project=${ARGUS_DASHBOARDS_PROJECT:-argus-dashboards-check}
export COMPOSE_PROJECT_NAME=$project
export ARGUS_IMAGE=unused ARGUS_BACKUP_DIR=/nonexistent ARGUS_RESOLVER_IP=192.0.2.53 ARGUS_NIP05_DENY_CIDRS=''
# Beside whatever else this host runs.
export ARGUS_SEARCH_SUBNET=10.88.157.0/24 ARGUS_SEARCH_IP_RANGE=10.88.157.128/25 ARGUS_OPENSEARCH_IP=10.88.157.2
export ARGUS_DASHBOARDS_GATE_SUBNET=10.88.160.0/29
export ARGUS_DASHBOARDS_SSO_SUBNET=10.88.163.0/29 ARGUS_DASHBOARDS_FRONT_SUBNET=10.88.164.0/29
export ARGUS_DASHBOARDS_EDGE_NETWORK=$project-edge ARGUS_BACKEND_NETWORK=$project-backend
export ARGUS_DASHBOARDS_PROXY_IP=10.88.162.2 ARGUS_DASHBOARDS_IP=10.88.162.3
export ARGUS_DASHBOARDS_PORT=${ARGUS_DASHBOARDS_PORT:-15611} ARGUS_OPENSEARCH_HEAP=512m ARGUS_OPENSEARCH_MEM_LIMIT=2g
export ARGUS_DASHBOARDS_HOST=dash.test ARGUS_DASHBOARDS_OIDC_ISSUER=http://idp:8080 ARGUS_DASHBOARDS_OIDC_CLIENT_ID=argus
export ARGUS_DASHBOARDS_ALLOWED_GROUP=dashboard-viewers
image=${ARGUS_DASHBOARDS_IMAGE:-argus-dashboards:3.10.0-sso}
search_image=${ARGUS_OPENSEARCH_IMAGE:-argus-opensearch:3.10.1-sudachi-security}
node=/usr/share/opensearch-dashboards/node/bin/node
work=$(mktemp -d "${TMPDIR:-/var/tmp}/argus-dashboards.XXXXXX")
export ARGUS_OPENSEARCH_SECRETS_DIR=$work/secrets ARGUS_DASHBOARDS_TEST_WORK=$work

files=(-f "$root/deploy/compose.yaml" -f "$root/tests/dashboards/compose.yaml")
compose() { docker compose "${files[@]}" --profile search --profile dashboards --profile accounts "$@"; }
accounts() { compose run --rm --no-deps opensearch-accounts "$@"; }
as_root() { docker run --rm --network none --user 0 -v "$work:/work" -w /work --entrypoint bash "$image" -euc "$1"; }
clean() {
  docker rm -f "$project-client" "$project-browser" >/dev/null 2>&1 || true
  compose -f "$root/deploy/dashboards/emergency.yaml" down -v --remove-orphans >/dev/null 2>&1 || true
  docker network rm "$ARGUS_DASHBOARDS_EDGE_NETWORK" >/dev/null 2>&1 || true
}
# An image from before the last change would test the old rules.
docker run --rm --network none --entrypoint cat "$image" gate/rules.mjs gate/gate.mjs config/opensearch_dashboards.yml |
  cmp - <(cd "$root/deploy/dashboards" && cat rules.mjs gate.mjs opensearch_dashboards.yml) ||
  { echo "FAIL: $image is not built from deploy/dashboards as it is now" >&2 && exit 1; }
docker run --rm --network none --entrypoint cat "$search_image" config/opensearch.yml config/opensearch-security/roles.yml \
  accounts/config.yml accounts/roles_mapping.yml accounts/Accounts.java argus-entrypoint.sh |
  cmp - <(cd "$root/deploy/opensearch" && cat opensearch.yml security/{roles,config,roles_mapping}.yml security/Accounts.java entrypoint.sh) ||
  { echo "FAIL: $search_image is not built from deploy/opensearch as it is now" >&2 && exit 1; }
ended() {
  local status=$?
  ((status == 0)) || compose logs --tail 40 dashboards dashboards-gate traefik idp >&2 || true
  clean
  as_root 'rm -rf secrets key.pem jwks.json metrics' >/dev/null 2>&1 || true
  rm -rf "$work"
  exit "$status"
}
trap ended EXIT
clean

printf 'commit %s%s\n' "$(git -C "$root" rev-parse HEAD)" "$([[ -z $(git -C "$root" status --porcelain) ]] || echo ' with changes')"
docker image inspect "$image" "$search_image" --format '{{index .RepoTags 0}} {{.Id}}'
# As docs/operations.md §11.2 makes them: a directory that only root enters, the secret of the client, the keys of the provider.
provider_key() {
  docker run --rm --network none --user 0 -v "$work:/work" --entrypoint "$node" "$image" -e "
    const crypto = require('crypto'), fs = require('fs');
    const { privateKey, publicKey } = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
    fs.writeFileSync('/work/key.pem', privateKey.export({ type: 'pkcs8', format: 'pem' }), { mode: 0o644 });
    fs.writeFileSync('/work/jwks.json', JSON.stringify({ keys: [{ ...publicKey.export({ format: 'jwk' }), kid: 'k', alg: 'RS256', use: 'sig' }] }));"
}
chmod 0755 "$work" && mkdir -m 0777 "$work/metrics"
provider_key
as_root 'install -d -m 0700 secrets && printf %s client-secret-in-a-file >secrets/client-secret && cp jwks.json secrets/'
accounts prepare
# The labels as the file that Traefik reads (it refuses a name it does not know). Its Docker provider would need the socket.
compose config --format json | python3 -I -c '
import json, sys
login = json.load(sys.stdin)["services"]["dashboards"]
labels = dict(login["labels"])
assert labels.pop("traefik.enable") == "true" and labels.pop("traefik.docker.network") == sys.argv[1]
port = labels.pop("traefik.http.services.argus-dashboards.loadbalancer.server.port")
address = login["networks"]["dashboards-edge"]["ipv4_address"]
routes = {"http": {"services": {"argus-dashboards": {"loadBalancer": {"servers": [{"url": f"http://{address}:{port}"}]}}}}}
for name, value in labels.items():
    *path, last = name.split(".")[1:]
    at = routes
    for part in path:
        at = at.setdefault(part, {})
    if last in ("entrypoints", "middlewares"):
        value = value.split(",")
    elif value in ("true", "false") or value.isdigit():
        value = json.loads(value)
    at[last] = value
# On both ways in: no access log and no trace (the callback holds a code), and no password of the browser.
for name in "argus-dashboards", "argus-dashboards-login":
    route = routes["http"]["routers"][name]
    assert route["observability"] == {"accesslogs": False, "tracing": False, "metrics": True}, name
    assert "argus-dashboards-headers" in route["middlewares"], name
login = routes["http"]["routers"]["argus-dashboards-login"]
assert "argus-dashboards-rate" in login["middlewares"]
assert login["rule"].endswith("&& PathPrefix(`/auth/`)"), login["rule"]
assert login["priority"] > routes["http"]["routers"]["argus-dashboards"]["priority"]
assert routes["http"]["middlewares"]["argus-dashboards-rate"] == {"ratelimit": {"average": 1, "burst": 20}}
removed = routes["http"]["middlewares"]["argus-dashboards-headers"]["headers"]["customRequestHeaders"]
assert removed == {"Authorization": ""}
json.dump(routes, sys.stdout)' "$ARGUS_DASHBOARDS_EDGE_NETWORK" >"$work/routes.yaml"
docker network create --internal -o com.docker.network.bridge.gateway_mode_ipv4=isolated --subnet 10.88.162.0/29 \
  "$ARGUS_DASHBOARDS_EDGE_NETWORK" >/dev/null
compose up -d --wait --wait-timeout 240 opensearch dashboards-gate dashboards idp traefik
# One client with a way to OpenSearch itself, to the gate and to Dashboards; one where the reverse proxy is.
client() {
  docker create --name "$1" --network "$2" --user 0 "${@:4}" -v "$root:/repo:ro" -v "$work/secrets:/run/secrets:ro" \
    --entrypoint "$node" "$image" -e 'setInterval(() => {}, 1000)' >/dev/null
  docker network connect "$3" "$1"
  docker start "$1" >/dev/null
}
client "$project-client" "${project}_search" "${project}_dashboards-gate" --add-host "opensearch:$ARGUS_OPENSEARCH_IP"
docker network connect "${project}_dashboards-sso" "$project-client"
client "$project-browser" "${project}_dashboards-sso" "$ARGUS_DASHBOARDS_EDGE_NETWORK" --tmpfs /tmp \
  -e PROXY_IP=$ARGUS_DASHBOARDS_PROXY_IP
inside() { docker exec "$project-client" "$node" "/repo/tests/dashboards/$1.mjs" "${@:2}"; }
sso() { docker exec "$project-browser" "$node" /repo/tests/dashboards/sso.mjs "$@"; }
inside roles seed
# Side by side: they use different accounts and change nothing.
inside roles check &
roles=$!
inside live tokens
wait "$roles"
inside live check
sso check
sso marked

failures=0
fail() {
  printf 'FAIL: %s\n' "$1" >&2
  failures=$((failures + 1))
}
published() { compose ps --format '{{.Ports}}' "$@" | grep -oE '[^ ,]+->[0-9]+/tcp' || true; }
[[ -z $(published) ]] || fail "published: $(published)"
members() { docker network inspect "$1" --format '{{range .Containers}}{{.Name}} {{end}}' | tr ' ' '\n' | grep . | sort | xargs; }
docker network disconnect "$ARGUS_DASHBOARDS_EDGE_NETWORK" "$project-browser"
[[ $(members "$ARGUS_DASHBOARDS_EDGE_NETWORK") == "$project-dashboards-1 $project-traefik-1" ]] ||
  fail "on the network of the reverse proxy: $(members "$ARGUS_DASHBOARDS_EDGE_NETWORK")"
docker network connect "$ARGUS_DASHBOARDS_EDGE_NETWORK" "$project-browser"
reaches() { compose exec -T "$1" curl -sS -o /dev/null --max-time 4 "$2" 2>/dev/null; }
networks() { docker inspect "$project-$1-1" --format '{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}'; }
# Field 2 of the default route is 00000000: there must be none.
for at in dashboards-gate opensearch; do
  ! compose exec -T "$at" grep -qE '^[^[:space:]]+[[:space:]]+00000000[[:space:]]' /proc/net/route || fail "$at has a default route"
done
[[ $(networks dashboards) == "$ARGUS_DASHBOARDS_EDGE_NETWORK ${project}_dashboards-gate ${project}_dashboards-sso " ]] ||
  fail "Dashboards is on another network: $(networks dashboards)"
! reaches dashboards "http://$ARGUS_OPENSEARCH_IP:9200/" || fail 'Dashboards reaches OpenSearch past the gate'
! reaches dashboards-gate http://1.1.1.1/ || fail 'the gate has a way out'
# Neither who, nor what, nor a code, state, token or secret.
compose logs dashboards dashboards-gate traefik opensearch >"$work/logs" 2>&1
grep -q '^dashboards-gate.*"status":403' "$work/logs" || fail 'no refusal in the log'
grep -q 'OpenId authentication failed' "$work/logs" || fail 'no failed login in the log'
! grep -nE 'marker|mail\.test|evil\.test|code-|access-|state=|code=|eyJ|client-secret-in|_find|console/proxy|__Host-argus-dashboards=' "$work/logs" >&2 ||
  fail 'the log holds an address, a query or a secret'
# No secret in the settings of a container either; each service has its own files and no other.
passwords=$(docker exec "$project-client" bash -c 'cd /run/secrets && tail -qn +1 ingest serve scorer dashboards emergency monitor.curlrc admin.curlrc client-secret && echo && cat cookie-password' |
  grep -oE '[A-Za-z0-9_-]{22,}')
(($(wc -l <<<"$passwords") == 9)) || fail 'not nine secrets'
for name in opensearch dashboards dashboards-gate; do
  ! docker inspect "$project-$name-1" | grep -qFf <(printf '%s\n' "$passwords") || fail "a secret is in the settings of $name"
  ! grep -qFf <(printf '%s\n' "$passwords") "$work/logs" || fail 'a password is in the log'
done
((failures == 0)) || exit 1
printf '%s\n' 'ok: nothing is published; no way around the gate, one way out for the login; the logs and settings tell nothing'

# The provider away: at work, and at a start.
compose stop idp >/dev/null 2>&1
sso provider-down
compose up -d --no-deps --force-recreate dashboards >/dev/null 2>&1
sleep 20
[[ $(docker inspect "$project-dashboards-1" --format '{{.RestartCount}}') != 0 ]] || fail 'Dashboards starts without the provider'
sso refused
# A new key of the provider, a new password of an account and a new key of the cookie.
cp "$work/key.pem" "$work/old.pem"
provider_key
compose up -d --no-deps --force-recreate idp >/dev/null 2>&1
compose up -d --wait --wait-timeout 180 --no-recreate dashboards >/dev/null 2>&1
sso new-key
before=$(docker exec "$project-client" cat /run/secrets/serve)
as_root 'cp jwks.json secrets/jwks.json'
accounts apply
accounts rotate serve
sso new-key-applied
inside roles was "Basic $(printf %s "$before" | base64 -w 0)"
as_root 'rm secrets/cookie-password'
accounts prepare
compose restart dashboards >/dev/null 2>&1
sso rotated
sso expired
((failures == 0)) || exit 1

# A group that is none or several, or half a login: nothing is made, changed or sent.
secrets() { as_root 'cd secrets && sha256sum * && stat -c "%n %Y" *'; }
unchanged=$(secrets)
for wrong in ALLOWED_GROUP= ALLOWED_GROUP=, 'ALLOWED_GROUP=dashboard-viewers others' ALLOWED_GROUP=dashboard-viewers,others \
  'ALLOWED_GROUP=*' "ALLOWED_GROUP=x' ]" ALLOWED_GROUP=argus-admin OIDC_ISSUER= OIDC_CLIENT_ID= "OIDC_CLIENT_ID=x'"; do
  ! (export "ARGUS_DASHBOARDS_$wrong" && accounts prepare >/dev/null 2>&1) || fail "accounts are made with $wrong"
done
! (export ARGUS_DASHBOARDS_ALLOWED_GROUP=a,b && accounts rotate serve >/dev/null 2>&1) || fail 'a password changes beside half a login'
[[ $(secrets) == "$unchanged" ]] || fail 'a refused login changed the files'
inside roles serves
as_root 'cp -p secrets/client-secret . && : >secrets/client-secret'
! accounts apply >/dev/null 2>&1 || fail 'a login without the secret of its client'
as_root 'cp -p client-secret secrets/ && rm client-secret'
# With no provider at all, OpenSearch takes no token.
(export ARGUS_DASHBOARDS_ALLOWED_GROUP='' ARGUS_DASHBOARDS_OIDC_ISSUER='' ARGUS_DASHBOARDS_OIDC_CLIENT_ID='' && accounts apply)
sso no-login
as_root '! grep -q client_secret secrets/dashboards.yml' || fail 'the secret of the client stays without a login'
accounts apply
((failures == 0)) || exit 1
printf '%s\n' 'ok: exactly one group, an issuer and a client, or no login at all'

# A new version of Dashboards moves its objects to a new index, with a scroll and an alias swap.
inside live outdate
compose restart dashboards >/dev/null 2>&1
compose up -d --wait --wait-timeout 180 --no-recreate dashboards-gate dashboards
inside live migrated

inside live keep
# With the provider away: a password, on the loopback address only, and only when the file is named.
compose stop idp >/dev/null 2>&1
files+=(-f "$root/deploy/dashboards/emergency.yaml")
compose up -d --wait --wait-timeout 180 --no-deps dashboards-gate dashboards
[[ $(published) == "127.0.0.1:$ARGUS_DASHBOARDS_PORT->5601/tcp" ]] || fail "published: $(published)"
[[ $(networks dashboards) == "${project}_dashboards-front ${project}_dashboards-gate " ]] || fail 'Dashboards is on another network'
! reaches dashboards http://1.1.1.1/ || fail 'Dashboards has a way out'
sso refused
inside live emergency
((failures == 0)) || exit 1
printf '%s\n' 'ok: emergency.yaml publishes on 127.0.0.1 only, asks for a password, takes no token and is not behind the reverse proxy'
files=("${files[@]:0:4}")
compose up -d idp >/dev/null 2>&1
compose up -d --wait --wait-timeout 180 --no-deps dashboards-gate dashboards
[[ -z $(published) ]] || fail "still published: $(published)"
sso restored
((failures == 0)) || exit 1
printf '%s\n' 'ok: without the file the login of the provider is back'
