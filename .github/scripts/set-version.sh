#!/usr/bin/env bash
# Update the Rust package and the distributed skill to the same version.
set -euo pipefail

version=$1
skill=skills/luthiai/SKILL.md
metadata='/^metadata:$/,/^---$/'
version_line='^  version: "([^"]+)"$'
current=$(sed -nE "${metadata}s/$version_line/\1/p" "$skill")

if [[ -z "$current" || "$current" == *$'\n'* ]]; then
  echo "Expected one metadata.version in $skill" >&2
  exit 1
fi

cargo set-version "$version"
updated_skill=$(mktemp)
trap 'rm -f "$updated_skill"' EXIT
sed -E "${metadata}s/$version_line/  version: \"$version\"/" "$skill" > "$updated_skill"
cat "$updated_skill" > "$skill"
