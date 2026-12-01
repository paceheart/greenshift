#!/usr/bin/env bash
# Pin a new greenshift release in lein-greenshift: adds its checksums to
# src/lein_greenshift/pins.clj, makes it the default, and sets the
# plugin's version (project.clj, lein-plugin/README.md and the
# repository README) to match.
#
#   lein-plugin/scripts/bump-greenshift.sh vX.Y.Z
#
# For each target in TARGETS (the targets release.yml builds), it reads
# the checksum from the release's own .sha256 file and, when gh is
# installed and signed in, checks it against the digest GitHub's API
# reports for the binary asset; a disagreement stops it. Both come from
# GitHub, so check the checksum independently too (for example, against
# the release job's log, which prints it) before you commit: the plugin
# runs a binary only as far as this checksum vouches for it.
#
# Writes those files and nothing else. Needs curl, and
# jq with gh for the cross-check.
set -euo pipefail

TARGETS=(x86_64-unknown-linux-musl)
REPO=paceheart/greenshift

tag="${1:-}"
if ! [[ "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "usage: $0 vX.Y.Z (a release tag; pre-releases are not pinned)" >&2
    exit 2
fi
version="${tag#v}"
dir="$(cd "$(dirname "$0")/.." && pwd)"
pins="$dir/src/lein_greenshift/pins.clj"

if grep -q "^   \"$version\" " "$pins"; then
    echo "error: $version is already pinned in $pins" >&2
    exit 1
fi

entries=()
for target in "${TARGETS[@]}"; do
    asset="greenshift-$tag-$target"
    line="$(curl --fail --silent --show-error --location --proto '=https' --tlsv1.2 \
        "https://github.com/$REPO/releases/download/$tag/$asset.sha256")"
    sha="${line%% *}"
    name="${line##* }"
    if ! [[ "$sha" =~ ^[0-9a-f]{64}$ ]] || [ "$name" != "$asset" ]; then
        echo "error: $asset.sha256 does not read '<sha256>  $asset': $line" >&2
        exit 1
    fi
    if command -v gh >/dev/null && command -v jq >/dev/null && gh auth status >/dev/null 2>&1; then
        digest="$(gh api "repos/$REPO/releases/tags/$tag" |
            jq -r --arg name "$asset" '.assets[] | select(.name == $name) | .digest // ""')"
        if [ "$digest" != "sha256:$sha" ]; then
            echo "error: $asset: .sha256 file says $sha, GitHub's asset digest is '${digest:-none}'" >&2
            exit 1
        fi
        echo "$asset: $sha (matches GitHub's asset digest)"
    else
        echo "$asset: $sha (gh unavailable: not cross-checked against GitHub's asset digest)"
    fi
    entries+=("\"$target\" \"$sha\"")
done

entry="   \"$version\" {$(IFS=' '; echo "${entries[*]}")}"
tmp="$(mktemp "$pins.XXXXXX")"
trap 'rm -f "$tmp"' EXIT
awk -v entry="$entry" '{ print } /;; @pins@/ { print entry }' "$pins" |
    sed -E "s/^  \"[0-9.]+\"\)$/  \"$version\")/" > "$tmp"
grep -q "^  \"$version\")$" "$tmp" || { echo "error: could not set default-version in $pins" >&2; exit 1; }
mv "$tmp" "$pins"
trap - EXIT

# Not sed -i, which BSD sed (macOS) reads differently.
edit() {
    local file="$1" script="$2" out
    out="$(mktemp "$file.XXXXXX")"
    sed -E "$script" "$file" > "$out"
    cat "$out" > "$file"
    rm -f "$out"
}

edit "$dir/project.clj" \
    "s|^\(defproject org.clojars.paceheart/lein-greenshift \"[^\"]*\"|(defproject org.clojars.paceheart/lein-greenshift \"$version\"|"
edit "$dir/README.md" \
    "s|lein-greenshift \"[0-9]+\.[0-9]+\.[0-9]+\"|lein-greenshift \"$version\"|g; s|:version \"[0-9]+\.[0-9]+\.[0-9]+\"|:version \"$version\"|g"
edit "$dir/../README.md" "s|lein-greenshift \"[0-9]+\.[0-9]+\.[0-9]+\"|lein-greenshift \"$version\"|g"

echo "pinned greenshift $version; review with: git diff -- $dir"
