#!/usr/bin/env bash
set -euo pipefail

version=$(cat VERSION)
if [[ "${GITHUB_REF_TYPE:-}" == tag && "${GITHUB_REF_NAME#v}" != "$version" ]]; then
    printf 'Release tag %s does not match VERSION (%s).\n' "$GITHUB_REF_NAME" "$version" >&2
    exit 1
fi

package_version=$(cargo metadata --format-version 1 --locked \
    | jq -er '.resolve.root as $root | .packages[] | select(.id == $root) | .version')
if [[ "$package_version" != "$version" ]]; then
    printf 'Cargo package version %s does not match VERSION (%s).\n' "$package_version" "$version" >&2
    exit 1
fi
