#!/usr/bin/env bash
# Run the same changelog validation as the npm release workflow.
set -euo pipefail

exec bash "$(dirname "$0")/validate-changelog.sh" "$@"
