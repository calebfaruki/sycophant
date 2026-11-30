#!/usr/bin/env bash
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
readonly REPO_ROOT
SELF_PID=$$
readonly SELF_PID

patterns=(
  "while true.*kubectl.*port-forward.*(headscale|hello-world)"
  "kubectl.*port-forward.*(headscale|hello-world)"
  "${REPO_ROOT}/target/(debug|release)/deps/"
)
readonly -a patterns

found=0
sweep() {
  local sig=$1
  for pat in "${patterns[@]}"; do
    while read -r pid; do
      [ -z "$pid" ] && continue
      [ "$pid" = "$SELF_PID" ] && continue
      if [ "$sig" = "TERM" ]; then
        local cmd
        cmd=$(ps -p "$pid" -o command= 2>/dev/null | head -c 100)
        echo "  orphan PID $pid: ${cmd}" >&2
        found=1
      fi
      kill "-$sig" "$pid" 2>/dev/null || true
    done < <(pgrep -f "$pat" 2>/dev/null)
  done
}

sweep TERM
if [ "$found" = "1" ]; then
  sleep 1
  sweep KILL
fi

exit 0
