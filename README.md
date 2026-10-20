# OpenLaTeX

A local-first LaTeX workspace. Phase 1 is under implementation, not released.

The current desktop executable opens an ordinary folder through the native macOS picker and lists its files without moving or changing them. Cancelling another selection preserves the open folder. Editing, compilation, and recovery history remain required Phase 1 work; this is not a completed authoring release.

## Development

Requires Node 24.22.0 in PATH, npm, Rust 1.98 or newer, and Xcode. `.nvmrc` identifies the Node version. Dependency installation disables lifecycle scripts through `.npmrc`.

From the project root:

```sh
npm ci
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check
npm run build
npm run tauri -- build --no-bundle -- --locked
./target/release/openlatex
```

The built executable embeds the interface and local license documents; it does not require a running Node server. Public installers, signing/notarization, Intel qualification, and the managed TeX runtime have not been completed.

## Contribution checks

`.github/workflows/ci.yml` defines Mac Apple Silicon and Intel jobs for locked installation, Rust formatting/lint/tests, npm advisory checks, and a standalone desktop build. It uses commit-pinned setup actions, read-only repository permissions, no stored checkout credentials, and no signing or publication steps.

## License

Original application code: [AGPL-3.0-only](LICENSE). Dependencies retain their licenses; see [third-party notices](THIRD_PARTY_NOTICES.txt).
