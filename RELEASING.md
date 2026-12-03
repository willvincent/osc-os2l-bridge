# Releasing

Maintainer notes. Releases are unsigned universal macOS builds published as GitHub pre-releases. Signing and notarization will be added once the Apple Developer account is ready.

1. Bump the version in `package.json`, `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml`. A build updates `src-tauri/Cargo.lock`; commit it.
2. Run the tests: `cargo test --workspace`, `cargo test` in `src-tauri`, and `npm test`.
3. One-time setup: `rustup target add x86_64-apple-darwin aarch64-apple-darwin`.
4. Build: `npx tauri build --target universal-apple-darwin`.
5. Find the dmg in `src-tauri/target/universal-apple-darwin/release/bundle/dmg/` (named `..._universal.dmg`).
6. Check the binary is universal: `lipo -archs` on the executable inside the `.app` (under `Contents/MacOS/`) should print `x86_64 arm64`.
7. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
8. Publish: `gh release create vX.Y.Z --prerelease --notes-file NOTES.md <path to the dmg>`.
