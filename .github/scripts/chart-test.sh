#!/usr/bin/env bash
# Tests for the Helm chart in helm/deckwatch. CI runs them (ci.yml, Helm
# Lint); locally, with helm on the PATH:
#   bash .github/scripts/chart-test.sh
#
# Each case renders the chart with `helm template` and checks the deckwatch
# Deployment's replicas and update strategy, and which PersistentVolumeClaims
# the chart creates. The chart runs one replica, replaced with Recreate,
# whenever it mounts the data volume, or the filesystem registry's PVC unless
# that is ReadWriteMany: a rolling update's new pod on another node would wait
# for the old pod's ReadWriteOnce volume (Multi-Attach).
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
chart="$here/../../helm/deckwatch"
passed=0
failures=0

# deployment <helm template args...>: prints "<replicas> <strategy>" for the
# deckwatch Deployment. The strategy is RollingUpdate when the Deployment sets
# none, as that is Kubernetes' default.
deployment() {
  helm template t "$chart" --show-only templates/deployment.yaml "$@" | awk '
    /^spec:/ { spec = 1; next }
    /^[^ #-]/ { spec = 0 }
    spec && /^  [^ ]/ { in_strategy = ($1 == "strategy:") }
    spec && /^  replicas:/ { replicas = $2 }
    spec && in_strategy && /^    type:/ { strategy = $2 }
    END { print replicas, (strategy == "" ? "RollingUpdate" : strategy) }'
}

# pvcs <helm template args...>: prints the names of the PersistentVolumeClaims
# the chart renders, without the "t-deckwatch-" prefix, space-separated and
# sorted, or "-" for none.
pvcs() {
  local names
  names=$(helm template t "$chart" "$@" | awk '
    function flush() { if (kind == "PersistentVolumeClaim") print name; kind = ""; name = "" }
    /^---/ { flush(); next }
    /^kind:/ { kind = $2 }
    /^metadata:/ { meta = 1; next }
    /^[^ ]/ { meta = 0 }
    meta && /^  name:/ { name = $2 }
    END { flush() }' | sed 's/^t-deckwatch-//' | sort | tr '\n' ' ')
  names=${names% }
  printf '%s\n' "${names:--}"
}

# check <description> <replicas> <strategy> <PVCs, or -> [<helm template args>...]
check() {
  local desc=$1 want_deploy="$2 $3" want_pvcs=$4
  shift 4
  local got_deploy got_pvcs problems=""
  got_deploy=$(deployment "$@")
  got_pvcs=$(pvcs "$@")
  [ "$got_deploy" = "$want_deploy" ] || problems="$problems
    replicas and strategy: $got_deploy, want $want_deploy"
  [ "$got_pvcs" = "$want_pvcs" ] || problems="$problems
    PVCs: $got_pvcs, want $want_pvcs"
  if [ -z "$problems" ]; then
    passed=$((passed + 1))
    echo "ok   $desc"
  else
    failures=$((failures + 1))
    echo "FAIL $desc$problems"
  fi
}

pg=(--set database.url=postgres://user:pass@host:5432/deckwatch)
no_db=("${pg[@]}" --set database.persistence.enabled=false)
two=(--set replicaCount=2)

# --- The data volume (SQLite URL and persistence on) ------------------------

check "defaults: the data volume, one replica, Recreate" \
  1 Recreate db

check "urlFromSecret keeps the volume: the chart sees only the default url" \
  1 Recreate db \
  --set database.urlFromSecret.enabled=true \
  --set database.urlFromSecret.secretName=deckwatch-db "${two[@]}"

check "a ReadWriteMany data volume still runs one replica: SQLite has one writer" \
  1 Recreate db \
  --set database.persistence.accessMode=ReadWriteMany "${two[@]}"

check "a ReadWriteMany registry doesn't lift the data volume's limit" \
  1 Recreate "db registry" \
  --set registry.enabled=true --set registry.accessMode=ReadWriteMany "${two[@]}"

check "persistence off: no data volume, replicaCount and a rolling update" \
  2 RollingUpdate - \
  --set database.persistence.enabled=false "${two[@]}"

check "a Postgres url gets no data volume, even with persistence on" \
  2 RollingUpdate - \
  "${pg[@]}" "${two[@]}"

# --- The filesystem registry's PVC, without the data volume ----------------

check "filesystem registry (ReadWriteOnce): one replica, Recreate" \
  1 Recreate registry \
  "${no_db[@]}" --set registry.enabled=true "${two[@]}"

check "filesystem registry (ReadWriteOncePod): one replica, Recreate" \
  1 Recreate registry \
  "${no_db[@]}" --set registry.enabled=true \
  --set registry.accessMode=ReadWriteOncePod "${two[@]}"

check "filesystem registry (ReadWriteMany): replicaCount and a rolling update" \
  2 RollingUpdate registry \
  "${no_db[@]}" --set registry.enabled=true \
  --set registry.accessMode=ReadWriteMany "${two[@]}"

check "S3 registry: no PVC, replicaCount and a rolling update" \
  2 RollingUpdate - \
  "${no_db[@]}" --set registry.enabled=true --set registry.storage=s3 \
  --set registry.s3.bucket=my-deckwatch-registry "${two[@]}"

check "registry disabled: replicaCount and a rolling update" \
  2 RollingUpdate - \
  "${no_db[@]}" "${two[@]}"

echo
echo "$passed passed, $failures failed"
[ "$failures" = 0 ]
