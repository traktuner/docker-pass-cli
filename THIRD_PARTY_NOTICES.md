# Third-party notices

## Proton Pass CLI

- Project: https://github.com/protonpass/pass-cli
- Version and immutable source commit: `PROTON_PASS_VERSION` and
  `PROTON_PASS_COMMIT` in `Dockerfile`; the image records both as labels.
- License: GNU General Public License v3.0

The upstream Rust source files are compiled without modification. Before the
build, the workspace manifests are normalized: workspace members that upstream
no longer ships are removed from the `default-members` list in `Cargo.toml`,
and their orphaned packages and feature edges are removed from `Cargo.lock`.
The normalization never adds or changes a dependency version, source or
checksum. See `scripts/apply-upstream-lock-patch.sh`, `upstream-lock-patches`
and `README.md`. The lockfile and generated image SBOM record transitive Rust
dependencies and license metadata.
