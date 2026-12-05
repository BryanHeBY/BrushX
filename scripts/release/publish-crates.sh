#!/usr/bin/env bash
# Publish an exact release tag, resuming from versions already in crates.io.

set -euo pipefail

tag=${1:?expected release tag}
mode=${2:---check}
[[ $tag =~ ^brushx-shell-v[0-9]+\.[0-9]+\.[0-9]+$ && ( $mode == --check || $mode == --manual || $mode == --trusted ) ]] || {
    echo 'Usage: publish-crates.sh brushx-shell-vX.Y.Z [--check|--manual|--trusted]' >&2
    exit 2
}

cd "$(git rev-parse --show-toplevel)"
[[ $(git rev-parse HEAD) == "$(git rev-parse "refs/tags/$tag^{commit}")" && -z $(git status --porcelain) ]] || {
    echo "Check out $tag in a clean worktree first." >&2
    exit 1
}

# Include optional dependencies in the order and resolve the excluded editor
# through its own manifest. Cargo strips path dependencies when packaging.
packages=(
    brushx-reedline brushx-parser brushx-coreutils-builtins
    brushx-core brushx-winnow-args-adapter brushx-clap-adapter
    brushx-interactive brushx-builtins brushx-experimental-builtins
    brushx-shell brushx
)

entry=$(mktemp)
trap 'rm -f -- "$entry"' EXIT

registry_status() {
    local name=$1 version=$2 status
    status=$(curl --silent --show-error --retry 3 --connect-timeout 10 --max-time 30 \
        --output "$entry" --write-out '%{http_code}' \
        "https://index.crates.io/${name:0:2}/${name:2:2}/$name")
    case $status in
        404) echo new ;;
        200) jq -sr --arg version "$version" '
            (map(select(.vers == $version)) | .[0]) as $entry |
            if $entry == null then "missing"
            elif $entry.yanked then "yanked"
            else "published" end
        ' "$entry" ;;
        *) echo "crates.io index request for $name returned HTTP $status" >&2; return 1 ;;
    esac
}

package_version() {
    local package=$1 id
    if [[ $package == brushx-reedline ]]; then
        cargo metadata --locked --no-deps --format-version 1 \
            --manifest-path brushx-reedline/Cargo.toml | jq -er '.packages[0].version'
        return
    fi
    id=$(cargo pkgid --locked -p "$package")
    echo "${id##*[#@]}"
}

for package in brushx-shell brushx; do
    [[ $tag == "brushx-shell-v$(package_version "$package")" ]] || {
        echo "$tag does not match the manifest version of $package." >&2
        exit 1
    }
done

needs_publish=false
for package in "${packages[@]}"; do
    version=$(package_version "$package")
    state=$(registry_status "$package" "$version")
    case $state in
        published) echo "Available in crates.io: $package@$version"; continue ;;
        yanked) echo "The version $package@$version is yanked." >&2; exit 1 ;;
    esac

    needs_publish=true
    if [[ $mode == --check ]]; then
        echo "Pending ($state): $package@$version"
        continue
    fi
    if [[ $state == new && $mode == --trusted ]]; then
        echo "First publication of $package@$version requires an API token. Run --manual from the same tag." >&2
        exit 1
    fi

    if [[ $package == brushx-reedline ]]; then
        cargo publish --locked --registry crates-io --manifest-path brushx-reedline/Cargo.toml
    else
        cargo publish --locked --registry crates-io -p "$package"
    fi

    # A dependent package resolves its versioned dependencies from the index.
    for attempt in {1..60}; do
        state=$(registry_status "$package" "$version")
        [[ $state == published || $state == yanked ]] && break
        [[ $attempt == 60 ]] || sleep 5
    done
    if [[ $state != published ]]; then
        echo "$package@$version did not become usable in crates.io ($state)." >&2
        exit 1
    fi
done

if [[ $mode == --check && -n ${GITHUB_OUTPUT:-} ]]; then
    echo "needs_publish=$needs_publish" >> "$GITHUB_OUTPUT"
fi
