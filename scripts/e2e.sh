#!/usr/bin/env bash
# Thin wrapper; the real (cross-platform) runner is scripts/e2e.py.
set -euo pipefail
cd "$(dirname "$0")/.."
PY=$(command -v python3 || command -v python)
exec "$PY" scripts/e2e.py "$@"
