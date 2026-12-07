#!/usr/bin/env bash
#
# Re-records docs/assets/demo.gif from the current lintp binary using VHS.
#
# Usage:
#   ./scripts/record-demo.sh           # prepare fixture, record GIF, clean up
#   ./scripts/record-demo.sh --setup   # only prepare /tmp/lintp-demo (used by CI)
#   ./scripts/record-demo.sh --cleanup # remove /tmp/lintp-demo and /tmp/lintp-demo-bin
set -euo pipefail

DEMO_DIR="/tmp/lintp-demo"
BIN_DIR="/tmp/lintp-demo-bin"

cleanup() {
  rm -rf "$DEMO_DIR" "$BIN_DIR"
}

setup() {
  cleanup
  mkdir -p "$DEMO_DIR/src/components" "$DEMO_DIR/src/utils" "$DEMO_DIR/src/hooks" "$BIN_DIR"

  local bin="${LINTP_BIN:-}"
  if [ -z "$bin" ]; then
    echo "Building lintp release binary..."
    cargo build --release --quiet
    bin="./target/release/lintp"
  fi

  cp "$bin" "$BIN_DIR/lintp"
  chmod +x "$BIN_DIR/lintp"

  cat <<'EOF' > "$DEMO_DIR/lintp.yml"
lintp:
  custom-matchers:
    hook-file: 'startsWith($BASENAME, "use") && camelCase'

  config:
    .tsx:
      rule: "PascalCase"
      message: "Components must be PascalCase (see CONTRIBUTING.md)"
    "src/hooks/*":
      .ts: "hook-file"
    .ts: "kebab-case"
    .dir: "kebab-case"

  ignore:
    - node_modules
EOF

  touch \
    "$DEMO_DIR/src/components/Button.tsx" \
    "$DEMO_DIR/src/components/Card.tsx" \
    "$DEMO_DIR/src/components/navBar.tsx" \
    "$DEMO_DIR/src/utils/format-date.ts" \
    "$DEMO_DIR/src/utils/parse_query.ts" \
    "$DEMO_DIR/src/hooks/useAuth.ts"
}

case "${1:-}" in
  --setup)
    setup
    exit 0
    ;;
  --cleanup)
    cleanup
    exit 0
    ;;
  "")
    if ! command -v vhs >/dev/null 2>&1; then
      echo "error: vhs is required to record docs/assets/demo.gif (install via 'brew install vhs')" >&2
      exit 1
    fi
    trap cleanup EXIT
    setup
    vhs scripts/demo.tape
    ./scripts/check-file-size.sh
    ;;
  *)
    echo "Usage: $0 [--setup|--cleanup]" >&2
    exit 2
    ;;
esac
