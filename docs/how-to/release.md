# How to release

Use the same SemVer version for the `brushx` and `brushx-shell` packages. For
version `X.Y.Z`, use the tag `brushx-shell-vX.Y.Z` and the GitHub release title
`BrushX vX.Y.Z`. The tag format is also used by the
[binary installer](../../scripts/install/install.sh).

## Prepare the release commit

1. Increase the versions of the CLI packages and libraries shipping changes.
   Update dependency requirements where a package needs the new version.
   Review the workspace lockfile, release notes in
   [CHANGELOG.md](../../CHANGELOG.md), and
   [versioned migration guides](../reference/migrations.md#finalizing-a-guide-for-release).
   [Release-plz](https://release-plz.dev/docs/usage/update) can help plan
   versions and changelogs for later releases.
   Run `cargo package --locked -p <crate> ...` with all packages being released
   selected together. Cargo can verify the resulting packages against one
   another before the new versions reach crates.io.
2. Commit the preparation to `main`. Dispatch [CI](../../.github/workflows/ci.yaml)
   and the [installer matrix](../../.github/workflows/install-script.yaml) on
   `main` with `release_checks=true`. Both runs must succeed for that commit.
   The regular CI run continues to check macOS independently. Run a CD dry run
   to cover Intel Mac when shipping macOS archives.
3. Create the release tag on the verified commit. Dispatch
   [CD](../../.github/workflows/cd.yaml) on that tag with `stage_release=true`.
   The draft job checks both workflows, verifies the archives,
   checksums and attestations, and uploads the configured binaries and the
   documentation to the draft. Review its notes and asset list.

Prebuilt macOS archives are paused while Developer ID signing and notarization
are unavailable. Stable releases include six Linux and Windows binaries by
default. Ordinary CI continues to test macOS. After configuring signing and
notarization, set `BRUSHX_RELEASE_MACOS=true` to include both Mac archives and
enable live Mac installer checks.

## Configure Trusted Publishing

Create one GitHub Actions environment named `crates-io` for BrushX. Set its
deployment policy to selected tags and add the pattern `brushx-shell-v*`.
In each crate's settings on crates.io, add a GitHub Trusted Publisher with
these values:

| Field | Value |
| --- | --- |
| Repository owner | `BryanHeBY` |
| Repository name | `BrushX` |
| Workflow filename | `publish-crates.yaml` |
| Environment | `crates-io` |

The workflow exchanges its GitHub identity for a short-lived publishing token.
See the [crates.io setup guide](https://crates.io/docs/trusted-publishing).

## Publish crates

The [publishing script](../../scripts/release/publish-crates.sh) checks a clean
checkout of the exact tag. It reads each version from Cargo, walks the
dependency order, skips usable versions already in the index, and waits for
each newly uploaded version to appear before publishing its dependents.
`brushx-reedline` is an independent package and goes first.

Dispatch [Publish crates](../../.github/workflows/publish-crates.yaml) on the
same tag used to stage the GitHub draft. The default run checks the registry.
Set `publish=true` to upload all pending versions via Trusted Publishing. When
all versions already exist, the upload job is skipped. After an interrupted
publish, rerun the workflow on the same tag to pick up the remaining versions.

The first version of a new crate name requires a
[crates.io API token](https://crates.io/settings/tokens). Use the manual mode
from a clean worktree at the release tag and configure its Trusted Publisher
once the crate exists:

```bash
tag=brushx-shell-vX.Y.Z
git switch --detach "$tag"
scripts/release/publish-crates.sh "$tag" --check
cargo login --registry crates-io
scripts/release/publish-crates.sh "$tag" --manual
cargo logout --registry crates-io
```

## Publish the GitHub draft

1. Confirm every target crate is available and run
   `cargo install --locked brushx --version "=${tag#brushx-shell-v}"` in a clean
   environment.
2. Publish the verified draft with
   `gh release edit "$tag" --draft=false --latest`.
3. Dispatch the installer workflow with `live_release=true` to verify the
   stable release. The separate `live_canary` input tests the canary channel.
   Canary publication to `ghcr.io/bryanheby/brushx-canary` uses the repository
   variable `BRUSHX_PUBLISH_CANARY=true`.
