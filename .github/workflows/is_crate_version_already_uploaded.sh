#!/usr/bin/env bash

# Script requirements:
# - curl
# - jq
# - sort with `-V` flag, available in `coreutils-7`
#   On macOS this may require `brew install coreutils`.

# Fail on first error, on undefined variables, and on failures in pipelines.
set -euo pipefail

# Go to the repo root directory.
cd "$(git rev-parse --show-toplevel)"

# The first argument should be the name of a crate.
CRATE_NAME="$1"

CURRENT_VERSION="$(.github/workflows/get_current_crate_version.sh "$CRATE_NAME")" || \
    (echo >&2 "No crate named $CRATE_NAME found in workspace."; exit 1)
echo >&2 "Crate $CRATE_NAME current version: $CURRENT_VERSION"

# Report the version on stdout so the tagging job can use it without a checkout.
# The exit status tells the caller whether the version is new.
echo "$CURRENT_VERSION"

# Callers interpret exit status 7 as "already published". Since `curl` uses 7
# for connection failures, report request failures as 1.
CRATES_IO_RESPONSE="$(
    curl --silent --show-error \
        -A "trustfall is_version_already_uploaded.sh (https://github.com/obi1kenobi/trustfall/)" \
        "https://crates.io/api/v1/crates/$CRATE_NAME"
)" || exit 1
if [[ "$CRATES_IO_RESPONSE" == '{"errors":[{"detail":"Not Found"}]}' ]]; then
    echo >&2 "This crate was not previously published on crates.io"
    exit 0
fi

# The leading whitespace is important! With it, we know that every version is both
# preceded by and followed by whitespace. We use this fact to avoid matching
# on substrings of versions.
EXISTING_VERSIONS="
$( \
    echo "$CRATES_IO_RESPONSE" | \
    jq --exit-status -r .versions[].num \
)"
echo >&2 -e "Versions on crates.io:$EXISTING_VERSIONS\n"

# Use version sort (sort -V) to get all versions in ascending order, then use grep to:
# - grab the first line that matches the current version (--max-count=1)
# - only match full lines (--line-regexp)
OUTPUT="$( \
    echo -e "$EXISTING_VERSIONS" | \
    sort -V | \
    grep --line-regexp --max-count=1 "$CURRENT_VERSION" || true
)"

if [[ "$OUTPUT" == "$CURRENT_VERSION" ]]; then
    echo >&2 "The current version $CURRENT_VERSION is already on crates.io"
    exit 7
fi
