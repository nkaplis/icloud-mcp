#!/usr/bin/env bash
# Prints the section of CHANGELOG.md for one version: the release notes.
# Fails when there is none, so that a release cannot go out without notes.
#
#   scripts/release_notes.sh 1.2.3
set -euo pipefail

version="${1:?usage: release_notes.sh VERSION}"
cd "$(dirname "$0")/.."

notes="$(awk -v version="$version" '
  /^## / { wanted = ($2 == version || $2 == "[" version "]"); next }
  wanted
' CHANGELOG.md)"

if [[ -z "${notes//[[:space:]]/}" ]]; then
  echo "CHANGELOG.md has no section for $version (expected a line \"## $version\")" >&2
  exit 1
fi
printf '%s\n' "$notes"
