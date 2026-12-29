#!/usr/bin/env bash
# Verify the release assets before creating or updating a GitHub draft.

set -euo pipefail

tag=${1:?expected release tag}
assets_dir=${2:?expected asset directory}
release_macos=${3:?expected macOS release setting}
version=${tag#brushx-shell-v}

targets=(
    x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
    x86_64-unknown-linux-musl aarch64-unknown-linux-musl
    x86_64-pc-windows-msvc aarch64-pc-windows-msvc
)
case "$release_macos" in
    true) targets+=(x86_64-apple-darwin aarch64-apple-darwin) ;;
    false) ;;
    *) echo "Unexpected macOS release setting: $release_macos" >&2; exit 2 ;;
esac
archives=(brushx-docs.tar.gz)
for target in "${targets[@]}"; do
    if [[ $target == *-windows-msvc ]]; then
        archives+=("brushx-$target.zip")
    else
        archives+=("brushx-$target.tar.gz")
    fi
done

notes=$(mktemp)
trap 'rm -f -- "$notes"' EXIT
awk -v heading="## [$version]" '
    /^## / && found { exit }
    index($0, heading " - ") == 1 { found=1; next }
    found { print }
    END { if (!found) exit 1 }
' CHANGELOG.md | sed -E \
    "s@\\]\\((docs/|brushx-(core|interactive|parser)/)@](https://github.com/$GITHUB_REPOSITORY/blob/$GITHUB_SHA/\\1@g" > "$notes"
[[ -s $notes ]]

cd "$assets_dir"
assets=()
for archive in "${archives[@]}"; do
    if [[ $archive == *-pc-windows-msvc.zip ]]; then
        checksum_base=${archive%.zip}
    elif [[ $archive == brushx-docs.tar.gz ]]; then
        checksum_base=$archive
    else
        checksum_base=${archive%.tar.gz}
    fi
    sha256sum --check --strict "$checksum_base.sha256"
    sha512sum --check --strict "$checksum_base.sha512"
    gh attestation verify "$archive" --repo "$GITHUB_REPOSITORY" \
        --signer-workflow "$GITHUB_REPOSITORY/.github/workflows/cd.yaml" \
        --source-ref "refs/tags/$tag" --source-digest "$GITHUB_SHA" \
        --deny-self-hosted-runners >/dev/null
    assets+=("$archive" "$checksum_base.sha256" "$checksum_base.sha512")
done

# List releases with authenticated access so drafts are visible too.
release=$(gh api --paginate "repos/$GITHUB_REPOSITORY/releases?per_page=100" |
    jq -cs --arg tag "$tag" '[.[][] | select(.tag_name == $tag)] | first // empty')
if [[ -n $release ]]; then
    if ! jq -e '.draft' <<< "$release" >/dev/null; then
        echo "The release for $tag is already public." >&2
        exit 1
    fi
    if [[ $release_macos == false ]] && jq -e 'any(.assets[]; .name | contains("-apple-darwin."))' <<< "$release" >/dev/null; then
        echo "The draft for $tag already contains macOS assets." >&2
        exit 1
    fi
    gh release upload "$tag" "${assets[@]}" --clobber
else
    gh release create "$tag" "${assets[@]}" --draft --verify-tag \
        --title "BrushX v$version" --notes-file "$notes"
fi
