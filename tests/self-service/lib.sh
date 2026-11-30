# shellcheck shell=bash
set -euo pipefail

VALUES=$(helm get values sycophant -n sycophant-system --all -o json)
ISSUER=$(printf '%s' "$VALUES" | jq -r .idp.issuer)
readonly ISSUER
readonly ADMIN_GROUP="sycophant:tenant-admins"
SYSADMIN=$(printf '%s' "$VALUES" | jq -r .selfService.sysadmin)
# shellcheck disable=SC2034  # used by the scripts that source this file.
readonly SYSADMIN
# shellcheck disable=SC2034  # used by the scripts that source this file.
readonly CLEANER="system:serviceaccount:sycophant-system:reap-tenant-files"

user() { printf '%s#%s' "$ISSUER" "$1"; }

drop_ns() {
  kubectl patch namespace "$1" --type=merge \
    -p '{"metadata":{"finalizers":null}}' >/dev/null 2>&1 || true
  kubectl delete namespace "$1" --ignore-not-found --wait=false
}

drop_tenant() {
  kubectl delete configmap "provision-tenant-$1" -n sycophant-system \
    --ignore-not-found
  kubectl delete configmap "$1" -n sycophant-entitlements --ignore-not-found
  drop_ns "tenant-$1"
}

cleaner_unfinalize() {
  kubectl patch namespace "$1" --as="$CLEANER" --type=json -p '[
    {"op":"test","path":"/metadata/finalizers/0",
      "value":"sycophant.md/tenant-data"},
    {"op":"remove","path":"/metadata/finalizers/0"}'"${2:+,$2}]"
}

cleaner_jobs() {
  kubectl get jobs -n sycophant-system -o json | jq '[.items[]
    | select(any(.metadata.ownerReferences[]?;
        .kind == "CronJob" and .name == "reap-tenant-files"))]'
}

as_admin() {
  local who="$1"
  shift
  kubectl --as="$who" --as-group="$ADMIN_GROUP" "$@"
}

sha_prefix() { openssl dgst -sha256 | awk '{print $NF}' | cut -c1-"$1"; }

owner_hash() { printf '%s' "$1" | sha_prefix 16; }

hex10() { printf '%s' "$1" | sha_prefix 10; }

tenant_hash() { printf '%s\n%s' "$1" "$2" | sha_prefix 10; }

tenant_command() {
  local hash="${3:-$(tenant_hash "$2" "$1")}"
  cat <<EOF
apiVersion: v1
kind: ConfigMap
metadata:
  name: provision-tenant-$hash
  namespace: sycophant-system
  labels:
    app.kubernetes.io/part-of: sycophant
    sycophant.md/command: "true"
  annotations:
    sycophant.md/target: "$1"
data:
  tenant: "$hash"
  capacity: 2Gi
  owner: "$2"
  owner-hash: "$(owner_hash "$2")"
EOF
}

record() {
  cat <<EOF
apiVersion: v1
kind: ConfigMap
metadata:
  name: "$1"
  namespace: sycophant-entitlements
data:
  owner: "$2"
EOF
}

tenant_ns() {
  cat <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: "$1"
  finalizers: ["sycophant.md/tenant-data"]
  labels:
    app.kubernetes.io/part-of: sycophant-tenant
    pod-security.kubernetes.io/enforce: restricted
    pod-security.kubernetes.io/enforce-version: latest
    pod-security.kubernetes.io/warn: restricted
    pod-security.kubernetes.io/audit: restricted
    sycophant.md/owner: "$(owner_hash "$2")"
EOF
  if [ -n "${3:-}" ]; then
    printf '    cleanup.kyverno.io/ttl: "%s"\n' "$3"
  fi
  cat <<EOF
  annotations:
    sycophant.md/owner: "$2"
EOF
}

labelled_command() {
  local name target="$2" kv
  name="$1-$(hex10 "$2")"
  local literals=()
  shift 2
  for kv in "$@"; do literals+=(--from-literal="$kv"); done
  kubectl create configmap "$name" ${literals[@]+"${literals[@]}"} \
    --dry-run=client -o yaml |
    kubectl label --local -f - -o yaml app.kubernetes.io/part-of=sycophant \
      sycophant.md/command=true |
    kubectl annotate --local -f - -o yaml "sycophant.md/target=$target"
}

suspend_command() {
  kubectl create configmap suspend-tenant --from-literal="$1" \
    --dry-run=client -o yaml |
    kubectl label --local -f - -o yaml app.kubernetes.io/part-of=sycophant \
      sycophant.md/command=true
}

refused() {
  local want="$1" what="$2" err
  shift 2
  if err=$("$@" 2>&1 >/dev/null); then
    echo "$what was admitted"
    exit 1
  fi
  case "$err" in
    *"$want"*) echo "$what refused: $err" ;;
    *)
      echo "$what refused, but not with '$want': $err"
      exit 1
      ;;
  esac
}

installer_for() {
  local id="${1//-/}"
  printf 'provision-tenant-%s' "${id:0:10}"
}

wait_job_succeeded() {
  kubectl wait --for=create --for=condition=Complete "job/$1" \
    -n sycophant-system --timeout=280s >/dev/null || {
    echo "installer Job $1 did not succeed"
    exit 1
  }
}

wait_owner_grant() {
  for _ in $(seq 1 60); do
    [ "$(kubectl auth can-i create configmaps -n "$1" --as="$2")" = yes ] &&
      return 0
    sleep 2
  done
  echo "$2 never got the owner grant in $1"
  exit 1
}

wait_reaper_runs() {
  local n
  for _ in $(seq 1 "$4"); do
    n=$(cleaner_jobs | jq --arg t "$1" \
      "[.[] | select(.metadata.creationTimestamp > \$t) | select($2)] | length")
    [ "$n" -ge "$3" ] && return 0
    sleep 2
  done
  return 1
}

extra_rules() {
  local baseline="system:serviceaccount:sycophant-system:no-bindings-probe" b w
  b=$(mktemp)
  w=$(mktemp)
  kubectl auth can-i --list -n "$1" --as="$baseline" --no-headers | sort >"$b"
  kubectl auth can-i --list -n "$1" --as="$2" --no-headers | sort >"$w"
  comm -13 "$b" "$w" | tr -s ' ' | sed 's/ $//'
  rm -f "$b" "$w"
}
