# How to release

Cargo and `brushx --version` use the SemVer number `0.1.0`. The Git tag and
GitHub release title are `brushx-shell-v0.1.0` and `BrushX v0.1.0`, respectively.
The tag format is also used by the [binary installer](../../scripts/install/install.sh).

## Prepare the release commit

1. Review the manifest versions, workspace lockfile, release notes in
   [CHANGELOG.md](../../CHANGELOG.md), and
   [versioned migration guides](../reference/migrations.md#finalizing-a-guide-for-release).
   [Release-plz](https://release-plz.dev/docs/usage/update) can help plan
   versions and changelogs for later releases.
2. Commit the preparation to `main`. Confirm that the main CI and the
   [installer matrix](../../.github/workflows/install-script.yaml) succeed for
   that commit. Run the installer workflow manually on `main` if it did not
   start automatically. Run a CD dry run on that commit to cover Intel Mac.
3. Create the release tag on the verified commit. Dispatch
   [CD](../../.github/workflows/cd.yaml) on that tag with `stage_release=true`.
   The draft job checks both successful workflows, verifies the archives,
   checksums and attestations, and uploads all eight binaries and the
   documentation to the draft. Review its notes and asset list.

## Publish crates

The [publishing script](../../scripts/release/publish-crates.sh) checks a clean
checkout of the exact tag. It reads each version from Cargo, walks the
dependency order, skips usable versions already in the index, and waits for
each newly uploaded version to appear before publishing its dependents.
`brushx-reedline` is an independent package and goes first.

The initial version of each new crate name must be uploaded with a
[crates.io API token](https://crates.io/settings/tokens) before configuring
[Trusted Publishing](https://crates.io/docs/trusted-publishing). Run this
from a clean worktree at the release tag:

```bash
git switch --detach brushx-shell-v0.1.0
scripts/release/publish-crates.sh brushx-shell-v0.1.0 --check
cargo login --registry crates-io
scripts/release/publish-crates.sh brushx-shell-v0.1.0 --manual
cargo logout --registry crates-io
```

For later versions, register `BryanHeBY/BrushX` with workflow filename
`publish-crates.yaml` and environment `crates-io` in each crate's settings.
Dispatch [Publish crates](../../.github/workflows/publish-crates.yaml) on the
release tag. The default run checks the registry. Set `publish=true` to
upload pending versions via Trusted Publishing. When all versions already
exist, the upload job is skipped. A new crate can be uploaded manually from
the same tag after its dependencies are visible, and the workflow can then
be rerun.

## Publish the GitHub draft

1. Confirm every target crate is available and run
   `cargo install --locked brushx --version 0.1.0` in a clean environment.
2. Publish the verified draft with
   `gh release edit "$tag" --draft=false --latest`.
3. Dispatch the installer workflow with `live_release=true` to verify the
   stable release. The separate `live_canary` input tests the canary channel.
   Canary publication to `ghcr.io/bryanheby/brushx-canary` uses the repository
   variable `BRUSHX_PUBLISH_CANARY=true`.
