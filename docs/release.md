# Releasing Anode for macOS

## Where it can be sold or shared

**Signed and notarized, outside the Mac App Store**, is the way to share all of
Anode. TestFlight is possible for a team, with less working.

TestFlight and the store both require the App Sandbox. Tried on 2026-12-31:

| In the sandbox | Result |
| --- | --- |
| As it is | Finds neither `esptool` nor `mpremote`, so no flashing or running |
| With read-write access to the whole disk as a temporary exception, and `HOME` set back to the real one at startup | Finds the tools. Running code, saving a board's code and flashing a Pico work |
| ESP32 sketches with `arduino-cli`, same setup | Fail: macOS blocks a library the core's own `esptool` unpacks |

Not tried there: the terminal, coding agents, PlatformIO, and flashing an ESP32.
The exception is meant for a transition and Apple reviews it, so expect outside
testers and the store to be refused. Internal testers need no review.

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
