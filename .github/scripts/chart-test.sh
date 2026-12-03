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
# for the old pod's ReadWriteOnce volume (Multi-Attach). The last cases check
# the encryption key's Secret.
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

# --- The encryption key Secret ----------------------------------------------
#
# Once the key changes, deckwatch can't decrypt any credential it stored. With
# encryptionKey.existingSecret set, the chart renders no Secret and the
# Deployment reads that one. Otherwise the chart's Secret holds
# encryptionKey.value, or else the key the Secret already has (`lookup`), or
# else a new random one. GitOps tools apply the value and existingSecret
# renders as they are, so those must not change at all.

# report <description> [<problems>]: count and print one case's result.
report() {
  if [ -z "${2:-}" ]; then
    passed=$((passed + 1))
    echo "ok   $1"
  else
    failures=$((failures + 1))
    echo "FAIL $1$2"
  fi
}

# key_secret <chart dir> <helm template args...>: the document the chart
# renders for the key's Secret, or nothing if it renders none.
key_secret() {
  local dir=$1
  shift
  helm template t "$dir" "$@" | awk '
    /^---/ { keep = 0 }
    $0 == "# Source: deckwatch/templates/secret-encryption-key.yaml" { keep = 1 }
    keep'
}

# key_of <document>: the encryption-key value in a Secret document, quotes
# removed.
key_of() {
  printf '%s\n' "$1" | awk '$1 == "encryption-key:" { gsub(/"/, "", $2); print $2 }'
}

# random_key <base64 value>: true if it decodes to 32 letters and digits, the
# chart's randAlphaNum 32.
random_key() {
  printf '%s' "$1" | base64 -d 2>/dev/null | grep -Eqx '[A-Za-z0-9]{32}'
}

# key_ref <helm template args...>: the Secret the Deployment's
# DECKWATCH_ENCRYPTION_KEY reads.
key_ref() {
  helm template t "$chart" --show-only templates/deployment.yaml "$@" | awk '
    /- name: DECKWATCH_ENCRYPTION_KEY$/ { found = 1; next }
    found && /^ *name: / { print $2; exit }'
}

chart_version=$(awk '$1 == "version:" { print $2 }' "$chart/Chart.yaml")
app_version=$(awk '$1 == "appVersion:" { gsub(/"/, "", $2); print $2 }' "$chart/Chart.yaml")

# secret_doc <encryption-key line value>: the Secret as the chart renders it
# for release "t", byte for byte. Its name, labels and annotations are what a
# GitOps tool compares, so any change to them shows up as a diff there.
secret_doc() {
  cat <<EOF
# Source: deckwatch/templates/secret-encryption-key.yaml
apiVersion: v1
kind: Secret
metadata:
  name: t-deckwatch-encryption-key
  labels:
    helm.sh/chart: deckwatch-$chart_version
    app.kubernetes.io/name: deckwatch
    app.kubernetes.io/instance: t
    app.kubernetes.io/version: "$app_version"
    app.kubernetes.io/managed-by: Helm
  annotations:
    "helm.sh/resource-policy": keep
    "argocd.argoproj.io/compare-options": IgnoreExtraneous
    "argocd.argoproj.io/sync-options": Prune=false
type: Opaque
data:
  encryption-key: $1
EOF
}

# doc_problems <want> <got>: nothing if they match, else their diff.
doc_problems() {
  if [ "$1" != "$2" ]; then
    printf '\n    the Secret differs (< want, > got):\n'
    diff <(printf '%s\n' "$1") <(printf '%s\n' "$2") | sed 's/^/    /' || true
  fi
}

# uses_existing <description> <helm template args...>: the chart renders no
# Secret, and the Deployment reads deckwatch-key.
uses_existing() {
  local desc=$1 problems="" ref
  shift
  [ -z "$(key_secret "$chart" "$@")" ] || problems="$problems
    the chart rendered its own Secret"
  ref=$(key_ref "$@")
  [ "$ref" = deckwatch-key ] || problems="$problems
    the Deployment reads $ref, want deckwatch-key"
  report "$desc" "$problems"
}

value=(--set encryptionKey.value=stable-key)
existing=(--set encryptionKey.existingSecret=deckwatch-key)

report "encryptionKey.value: the Secret holds it, rendered exactly as before" \
  "$(doc_problems "$(secret_doc '"c3RhYmxlLWtleQ=="')" "$(key_secret "$chart" "${value[@]}")")"

uses_existing "encryptionKey.existingSecret: no Secret, the Deployment reads that one" \
  "${existing[@]}"

uses_existing "existingSecret and value: existingSecret wins, as before" \
  "${existing[@]}" "${value[@]}"

# helm template renders without a cluster, so lookup finds nothing there:
# every render makes a new key, which is why GitOps tools need value or
# existingSecret.
first=$(key_secret "$chart")
second=$(key_secret "$chart")
problems=$(doc_problems "$(secret_doc KEY)" \
  "$(printf '%s\n' "$first" | sed 's/^  encryption-key: .*/  encryption-key: KEY/')")
random_key "$(key_of "$first")" || problems="$problems
    the key isn't 32 random letters and digits: $(key_of "$first")"
[ "$(key_of "$first")" != "$(key_of "$second")" ] || problems="$problems
    two renders made the same key"
report "neither set, no cluster (helm template): a new random key each render" "$problems"

# lookup does find the Secret on helm install and upgrade. Render a copy of
# the chart whose lookup returns a given Secret instead.
stubbed=$(mktemp -d)
trap 'rm -rf "$stubbed"' EXIT
cp -R "$chart" "$stubbed/deckwatch"

# with_lookup <expression>: make the copy's lookup return <expression>.
with_lookup() {
  local src="$chart/templates/secret-encryption-key.yaml"
  local dst="$stubbed/deckwatch/templates/secret-encryption-key.yaml"
  sed 's|lookup "v1" "Secret" \.Release\.Namespace \$name|'"$1"'|' "$src" >"$dst"
  grep -qF -- "$1" "$dst"
}

kept='(dict "data" (dict "encryption-key" "a2VwdC1rZXk="))'
if with_lookup "$kept"; then
  report "neither set, the Secret exists: its key is kept, rendered as before" \
    "$(doc_problems "$(secret_doc '"a2VwdC1rZXk="')" "$(key_secret "$stubbed/deckwatch")")"

  report "value set, the Secret exists: value still wins" \
    "$(doc_problems "$(secret_doc '"c3RhYmxlLWtleQ=="')" \
      "$(key_secret "$stubbed/deckwatch" "${value[@]}")")"

  with_lookup '(dict "data" (dict "other" "eA=="))' || true
  key=$(key_of "$(key_secret "$stubbed/deckwatch")")
  problems=""
  random_key "$key" || problems="
    the key isn't 32 random letters and digits: $key"
  report "neither set, the Secret has no encryption-key: a new random key" "$problems"
else
  report "lookup stub" "
    the lookup call in templates/secret-encryption-key.yaml wasn't found;
    update with_lookup in this script to match it"
fi

echo
echo "$passed passed, $failures failed"
[ "$failures" = 0 ]
