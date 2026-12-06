#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 1 ]; then
    echo "用法: $0 <WINDOWS_LAN_IP[:PORT]> [额外参数...]" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# shellcheck source=mac-env.sh
source "$SCRIPT_DIR/mac-env.sh"

cd "$REPO_ROOT"
exec cargo run --release -p app -- connect "$@"
