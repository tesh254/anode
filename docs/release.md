# Releasing Anode for macOS

## Where it can be sold or shared

**Outside the Mac App Store, signed and notarized by Apple.** The store requires
the App Sandbox, and TestFlight does too. Anode was tried in it on 2026-12-31: it
could not find `esptool` or `mpremote`, so it could not flash or run anything.
The terminal, coding agents and compilers depend on the same freedom. A store
version would have to replace those tools with built-in ones.

## Once

1. Join the Apple Developer Program.
2. Create a **Developer ID Application** certificate in Xcode, under
   Settings → Accounts → Manage Certificates.
3. Store the notarization login: `xcrun notarytool store-credentials anode`.

## Each release

1. Set `version` in `Cargo.toml` and `anode-core/Cargo.toml`.
2. Run the checks in the README, and `cargo audit`.
3. Run `SIGN_IDENTITY="Developer ID Application: …" NOTARY_PROFILE=anode ./scripts/bundle-macos.sh`.
4. Open the disk image on a Mac that has never built Anode.

The app is for Apple silicon only. Licences of the crates it contains are in
`Contents/Resources/Third-Party-Notices.txt`.
