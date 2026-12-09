# Releasing

Maintainer notes. Releases are unsigned universal macOS builds published as GitHub pre-releases. The bundle is ad-hoc signed (`bundle.macos.signingIdentity` is `"-"` in `src-tauri/tauri.conf.json`), so it is sealed with the bundle id as its identifier. Developer ID signing and notarization will be added once the Apple Developer account is ready.

1. Bump the version in `package.json`, `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml`. A build updates `src-tauri/Cargo.lock`; commit it.
2. Rebuild the manual so it carries the new version: `python3 docs/manual/build.py` (needs Chrome/Chromium 131+, and Ghostscript for the contents page numbers), then `cp docs/manual/build/manual.pdf "docs/manual/User Manual.pdf"` and commit it with the bump, before tagging. The dmg gets it injected (next paragraph); the Windows zip gets it from CI.
3. Run the tests: `cargo test --workspace`, `cargo test` in `src-tauri`, and `npm test`.
4. One-time setup: `rustup target add x86_64-apple-darwin aarch64-apple-darwin`.
5. Build: `npx tauri build --target universal-apple-darwin`.
6. Find the dmg in `src-tauri/target/universal-apple-darwin/release/bundle/dmg/` (named `..._universal.dmg`).
7. Check the binary is universal: `lipo -archs` on the executable inside the `.app` (under `Contents/MacOS/`) should print `x86_64 arm64`. Check the bundle is sealed: `codesign --verify --deep --strict --verbose=2 "<the .app>"` should pass, and `codesign -dv "<the .app>"` should show `Identifier=com.willvincent.osc-os2l-bridge` and `Signature=adhoc`.
   Inject the manual into the dmg and place its icon in the window (Tauri cannot add a file beside the app): `python3 -m venv /tmp/dsv && /tmp/dsv/bin/pip install ds_store mac_alias`, then `/tmp/dsv/bin/python scripts/add-manual-to-dmg.py "<tauri dmg>" "docs/manual/User Manual.pdf" "<out dmg>"`. Attach the result read-only and re-run `codesign --verify` on the .app inside.
8. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
9. Publish: `gh release create vX.Y.Z --prerelease --notes-file NOTES.md <path to the injected dmg>`, and upload the Windows zip from the tag's CI run as well (`gh release upload vX.Y.Z OSC-to-OS2L-Bridge-windows-x64.zip` after downloading the `windows-release` artifact).
