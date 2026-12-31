# Vendored: tinyasr

Source: <https://github.com/dkaraush/tinyasr>, commit `c2e03f26442ab2e4b9e14c3919a85eede2f86d84`
(Apache-2.0, see `LICENSE`).

Why a copy: the crates.io release (0.1.0) lacks language detection, and a Git dependency would make every
build clone a 2 GB repository (it holds the models).

Changes from upstream:

- `src/lib.rs`: `#![allow(warnings, clippy::all)]`, so our lints do not apply to it;
- `rustfmt.toml`: keeps `cargo fmt --all` off the upstream formatting.

To update: copy `Cargo.toml`, `LICENSE`, `src` and `include` from the new commit, reapply the changes above,
and check that the models in `models/manifest.json` still match.
