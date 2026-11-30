# shellcheck shell=bash disable=SC2034 # the sourcing scripts read these

GGUF_PATH="${GGUF_PATH:-$HOME/.cache/sycophant/weights/Qwen3.5-2B-Q4_K_M.gguf}"
readonly GGUF_PATH
# editorconfig-checker-disable-next-line
LLAMA_SERVER_REF="${LLAMA_SERVER_REF:-ghcr.io/ggml-org/llama.cpp:server@sha256:9f84380be42d6285a827629c809387349c3541aa8986f7536547ca33cc8dd47a}"
readonly LLAMA_SERVER_REF
readonly DEX_ISSUER="https://127.0.0.1:30443/dex"
readonly TAILNET_RELAY_ADDR="relay:9090"

readonly SYSADMIN_CONFIG_DIR="$REPO_ROOT/tmp/syco-config"
readonly SYSADMIN_EMAIL="e2e-sysadmin@sycophant.local"
readonly SYCO_PASSWORD_FILE="$REPO_ROOT/tmp/e2e-sysadmin-password"
readonly DEMO_SECRET="hello-world-demo-secret-DO-NOT-USE"

syco_credentials() {
  if [ -z "${SYCO_PASSWORD:-}" ]; then
    if [ ! -s "$SYCO_PASSWORD_FILE" ]; then
      mkdir -p "$(dirname "$SYCO_PASSWORD_FILE")"
      (
        umask 077
        head -c 256 /dev/urandom | LC_ALL=C tr -dc 'a-zA-Z0-9' |
          cut -c1-24 >"$SYCO_PASSWORD_FILE"
      )
    fi
    SYCO_PASSWORD="$(cat "$SYCO_PASSWORD_FILE")"
  fi
  export SYCO_PASSWORD
}

build_weights_image() {
  docker build -q -f "$REPO_ROOT/build/weights.Dockerfile" \
    --build-arg "GGUF=$(basename "$GGUF_PATH")" \
    -t weights:local "$(dirname "$GGUF_PATH")"
}
