#!/bin/bash

set -euo pipefail

if [[ $(id -u) -eq 0 ]]; then
  echo "Compile Studio tests as the CI user; this runner elevates only the test executable." >&2
  exit 1
fi

# shellcheck source=.expeditor/scripts/verify/shared.sh
source .expeditor/scripts/verify/shared.sh
prepare_linux_rust_tests

if command -v jq > /dev/null; then
  studio_test_jq=$(command -v jq)
else
  sudo -n HAB_LICENSE=accept-no-persist hab pkg install core/jq-static
  studio_test_jq="$(sudo -n HAB_LICENSE=accept-no-persist hab pkg path core/jq-static)/bin/jq"
fi

studio_test_artifacts=$(mktemp /tmp/hab-studio-test-artifacts-XXXXXX)
trap 'rm -f "$studio_test_artifacts"' EXIT

echo "--- Compiling privileged Studio environment tests as the CI user"
cargo test -p hab --features privileged-tests --test studio_env --no-run \
  --message-format=json-render-diagnostics > "$studio_test_artifacts"

# Cargo reports the exact executable, including its feature-dependent hash and target directory.
# Refuse missing/ambiguous artifacts rather than picking a stale binary.
studio_test_binary=$("$studio_test_jq" -er -s '
  [ .[]
    | select(.reason == "compiler-artifact")
    | select(.target.name == "studio_env" and .profile.test == true and .executable != null)
    | select(.target.kind | index("test"))
    | select(.features | index("privileged-tests"))
    | .executable
  ] | unique
  | if length == 1 then .[0] else error("Expected one privileged Studio test executable") end
' "$studio_test_artifacts")

if [[ ! -x "$studio_test_binary" ]]; then
  echo "Studio test executable is missing or not executable: $studio_test_binary" >&2
  exit 1
fi

# Listing is unprivileged and runs no test bodies. Check that the selected target actually
# contains privileged cases before reporting a successful root run with zero tests.
studio_test_list=$("$studio_test_binary" --ignored --list)
if [[ "$studio_test_list" != *": test"* ]]; then
  echo "No privileged Studio environment tests were compiled." >&2
  exit 1
fi

echo "--- Running only the privileged Studio environment tests as root"
sudo -n "$studio_test_binary" --ignored --nocapture
