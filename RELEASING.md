# Releasing

Maintainer notes. macOS releases are universal builds, signed with a Developer ID certificate and notarized by Apple.

Signing setup, once per machine:

- Create a **Developer ID Application** certificate (needs the Account Holder): in Keychain Access, Certificate Assistant > Request a Certificate From a Certificate Authority, saved to disk; upload that file at developer.apple.com/account/resources/certificates (+ > Developer ID Application > G2 Sub-CA); double-click the downloaded `.cer`. `security find-identity -v -p codesigning` then lists it.
- Create an App Store Connect API key (Users and Access > Integrations > App Store Connect API) and save the `.p8` outside the repo. It downloads only once.
- Export `APPLE_SIGNING_IDENTITY` (the certificate's full name, `Developer ID Application: ... (TEAMID)`), `APPLE_API_KEY` (key ID), `APPLE_API_ISSUER` (issuer ID) and `APPLE_API_KEY_PATH` (path to the `.p8`).

Without these, `npx tauri build` still works and ad-hoc signs (`bundle.macos.signingIdentity` is `"-"`).

1. Bump the version in `package.json`, `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml`. A build updates `src-tauri/Cargo.lock`; commit it.
2. Rebuild the manual so it carries the new version: `python3 docs/manual/build.py` (needs Chrome/Chromium 131+, and Ghostscript for the contents page numbers), then `cp docs/manual/build/manual.pdf "docs/manual/User Manual.pdf"` and commit it with the bump, before tagging. The dmg gets it injected (next paragraph); the Windows zip gets it from CI.
3. Run the tests: `cargo test --workspace`, `cargo test` in `src-tauri`, and `npm test`.
4. One-time setup: `rustup target add x86_64-apple-darwin aarch64-apple-darwin`.
5. Build: `scripts/release-macos.sh`. It builds, adds the manual to the dmg, signs, notarizes, staples and checks the result, and leaves it in `dist-release/`.
6. Open that dmg on a Mac that has never run the app and check it launches with only the normal "downloaded from the Internet" prompt.
7. Tag and push: `git tag vX.Y.Z && git push origin vX.Y.Z`.
8. Publish: `gh release create vX.Y.Z --notes-file NOTES.md <the dmg from dist-release/>`, and upload the Windows zip from the tag's CI run as well (`gh release upload vX.Y.Z OSC-to-OS2L-Bridge-windows-x64.zip` after downloading the `windows-release` artifact).
