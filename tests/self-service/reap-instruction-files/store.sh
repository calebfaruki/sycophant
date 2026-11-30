# shellcheck shell=bash
readonly FILER="http://localhost:8888/buckets/sycophant-instructions"

folder() { printf '%s/system:serviceaccount:%s:ag-a' "$FILER" "$1"; }

store_put() {
  printf '%s' "$2" | kubectl exec -i -n sycophant-system deploy/seaweedfs -- \
    curl -fsS -g -o /dev/null -T - "$(folder "$1")/AGENTS.md"
}

store_rm() {
  kubectl exec -n sycophant-system deploy/seaweedfs -- \
    curl -fsS -g -o /dev/null -X DELETE "$(folder "$1")/?recursive=true"
}

store_status() {
  kubectl exec -n sycophant-system deploy/seaweedfs -- \
    curl -sS -g -o /dev/null -w '%{http_code}' "$(folder "$1")/AGENTS.md"
}
