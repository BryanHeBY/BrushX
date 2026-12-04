# How to release

This guide is for BrushX maintainers. BrushX packages and assets are released
under the BrushX names and the [BrushX GitHub repository](https://github.com/BryanHeBY/BrushX).
Cargo and `brushx --version` use the SemVer number `0.1.0`. GitHub release
titles and tags use `BrushX v0.1.0` and `brushx-shell-v0.1.0`, respectively.

1. Install [release-plz](https://github.com/MarcoIeni/release-plz) and start
   from a clean, up-to-date `main` checkout.
2. Run `release-plz update` and review the selected package versions and
   changelog changes. For the first publication of a renamed crate, use
   its upstream API baseline for migration guidance and treat the
   `brushx-*` package as a new registry identity.
3. Review API changes and [finalize migration guides](../reference/migrations.md#finalizing-a-guide-for-release)
   after version selection. Run the [guide checks](../reference/migrations.md#validating-guides),
   semver checks against any published BrushX versions, package verification,
   and `cargo xtask ci full`.
4. Merge the release preparation into `main` with a
   `chore: prepare release` commit summary. Update the local checkout.
5. Authenticate to crates.io with `cargo login`. Publish the separate
   `brushx-reedline` package before `brushx-interactive` relies on a new
   editor version. See [Building BrushX](build.md#maintaining-the-reedline-vendor).
6. Run `release-plz release --backend github --git-token <TOKEN>`.
   Verify the published package names and versions and inspect the draft
   GitHub release and its migration links.
7. Publish the authorized draft with
   `gh release edit "$tag" --draft=false --latest`. The shell tag has the
   form `brushx-shell-v<VERSION>`. The CD workflow builds, attests, and
   attaches the `brushx-<target>` archives and checksums after publication.
8. Verify the release with `cargo install --locked brushx-shell` and the
   [binary installer](../../scripts/install/install.sh).

The installer and its tests follow the tag and asset names in
[the CD workflow](../../.github/workflows/cd.yaml). Canary publication to
`ghcr.io/bryanheby/brushx-canary` is enabled by the repository variable
`BRUSHX_PUBLISH_CANARY=true`.
