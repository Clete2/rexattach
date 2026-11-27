#!/usr/bin/env bash
# Runs go-semantic-release the way go-semantic-release/action does, without the
# action's Node 20 runtime, and writes the version it would release (or did)
# to the step's `version` output. The output is empty when there's nothing to
# release. Pass --dry to compute the version without creating a release.
#
# Needs GITHUB_TOKEN in the environment.
set -euo pipefail

dry=false
args=(--version-file --allow-initial-development-versions --token "$GITHUB_TOKEN")
if [ "${1:-}" = "--dry" ]; then
  dry=true
  args+=(--dry)
fi

bin="$RUNNER_TEMP/semantic-release"
if [ ! -x "$bin" ]; then
  curl -fsSL --retry 3 -o "$bin" \
    https://registry.go-semantic-release.xyz/downloads/linux/amd64/semantic-release
  chmod +x "$bin"
fi

status=0
"$bin" "${args[@]}" || status=$?
case "$status" in
  0) ;;
  # 65: no changes worth a release. 66: not on the release branch.
  65 | 66)
    echo "version=" >>"$GITHUB_OUTPUT"
    exit 0
    ;;
  *) exit "$status" ;;
esac

file=.version
if $dry; then file=.version-unreleased; fi
version=$(cat "$file")
rm -f "$file"
echo "version=$version" >>"$GITHUB_OUTPUT"
