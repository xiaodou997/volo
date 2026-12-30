# Volo macOS Platform

> Status: **Active baseline**
>
> Minimum OS: **macOS 26.0**
>
> Architecture: **Apple Silicon (arm64) only**

## Support contract

Volo's macOS platform contract starts at macOS 26.0 and does not maintain an Intel compatibility line.

| Contract | Value |
| --- | --- |
| Minimum runtime | macOS 26.0 |
| Architecture | arm64 / Apple Silicon only |
| Intel / x86_64 | Unsupported |
| Universal binary | Not produced |
| Tauri bundle minimum | `26.0` |
| Minimum-runtime CI | GitHub `macos-26` arm64 |
| Signing | Developer ID Application |
| Notarization | Apple notary service + stapled ticket |
| Native FFI | `objc2` framework crates under `platform/macos/` |
| Distribution channel | Signed/notarized Direct DMG / GitHub Release |
| App Store | Not a target while `macOSPrivateApi` is required |

## Native layer contract

macOS framework bindings are centralized under:

```text
src-tauri/src/platform/macos/
├── app.rs           # AppKit / NSApplication / NSImage
├── notification.rs  # UserNotifications
├── screen.rs        # ScreenCaptureKit primary-display single-frame capture
├── workspace.rs     # NSWorkspace / NSBitmapImageRep; no helper subprocesses
└── mod.rs
```

Higher-level `api/` and `core/` modules must call this layer instead of importing Objective-C bindings directly. The legacy `objc = "0.2"` dependency is forbidden; Volo's direct macOS binding stack is `objc2` + framework crates such as `objc2-app-kit`, `objc2-foundation`, and `objc2-user-notifications`.

`scripts/check-macos-native-layer.sh` enforces this boundary in the macOS 26 platform gate.

## Native workspace integration

`platform/macos/workspace.rs` is fully native on macOS 26+:

- application icons come from `NSWorkspace.iconForFile`, are natively resampled to 64×64 with `NSImage` drawing, and are encoded to PNG with `NSBitmapImageRep`;
- Finder reveal uses `NSWorkspace.activateFileViewerSelectingURLs` with file `NSURL`s;
- the previous `sips` and `open -R` subprocesses are removed;
- the native-layer guard rejects any `Command::new(...)` regression in this module.

A dedicated `macos_workspace_smoke` runs on the macOS 26 arm64 runner and verifies that a real system `.app` icon is returned as a valid 64×64 PNG data URI.

## Native screenshot integration (first part of #55)

The existing non-interactive single-image PNG data URI uses ScreenCaptureKit.
The primary display is selected by its system display ID, and the capture
configuration uses its logical dimensions and backing scale. The captured
pixel dimensions are checked before encoding PNG in memory. No stream is
kept alive, no capture file is written, and the clipboard is untouched.

Foreground requests may request Screen Recording authorization after Volo's
own permission check; headless requests only preflight system authorization,
and cannot display a prompt. Display lookup and capture share a ten-second
callback deadline (not including an explicit foreground permission request).
System errors, absence of an image, mismatched dimensions and timeout are
failures, never successful empty images.

The interactive region selection still deliberately uses the existing OS
selector until a native replacement preserves real drag/cancel and
multi-display behavior. It is not exposed to headless execution. Test
coverage includes synthetic image encoding, Retina/nominal dimensions and
callback failures; it does not imply real Screen Recording permission or
physical-monitor capture was tested. Before replacing the region selector or
freezing #55, verify primary display selection, PNG dimensions and visual
content against the prior release using controlled synthetic desktop content
on signed macOS 26+ (Retina, non-Retina, multiple displays, permission denied
and granted, cancel). Measure capture latency and memory before claiming
performance improvements.

### Region API experiment (not a replacement for the selector)

Apple's [display-space rectangle API](https://developer.apple.com/documentation/screencapturekit/scscreenshotmanager/captureimage(in:completionhandler:))
takes a global rectangle in screen **points**, including multi-display
rectangles, and returns one CGImage. It does not provide user selection UI.
Before implementing a custom multi-display AppKit overlay, determine the
actual output size and content from this API on the supported hardware.
A test-only probe uses the existing PNG encoder and deadline; routine CI
compiles the probe but does **not** run it or request Screen Recording.

Run only on a developer-controlled test desktop, after explicitly granting
Screen Recording to the test process. Do not enable this in CI or on an
ordinary desktop with personal content. Put solid sRGB red and blue
fixture backgrounds (for example, two full-screen HTML pages) on the
intended displays, with no menu, cursor, window overlaps, or other
content in the test rectangles. Choose the rectangle in Quartz global
screen points, not physical pixels or AppKit bottom-up coordinates.

```bash
cd src-tauri
# Example only: a 200x100 point rectangle inside a 2x red fixture.
# Replace these coordinates and expected pixel dimensions for your display.
VOLO_REGION_PROBE=100,100,200,100,400,200,red,red \
  cargo test --locked --lib platform::macos::screen::tests::native_region_fixture_probe -- --ignored --nocapture
```

The probe checks returned/decoded dimensions and four interior RGB samples
with tolerance; it does not write a screenshot, touch the clipboard, print
actual pixel values, or upload an artifact. It fails on denied permission,
missing/late image, different dimensions or wrong fixture content. It
cannot prompt or fall back. Use the reported actual dimensions on mismatch
to document observed scale; do not declare scale parity merely by changing
the expected value. Compare with the prior OS selector on the same displays.

| Case | Fixture / observation |
| --- | --- |
| Primary Retina, then secondary non-Retina | Known same-color rectangle; record point size and old/new pixel dimensions |
| Horizontally adjacent screens of different scales | Red left and blue right; same-sized portions either side of seam; verify both colors, record output dimensions |
| Display left of or above the primary | Negative x or y in Quartz space; fixture color verifies the correct monitor |
| Swap primary display | Verify content identity, not just image size |
| Disconnected display, cancellation, too-small drag | Future selector must cancel without capture; no implicit fallback/full-screen capture |
| Overlay/cursor and multiple requests | Future selector must disappear before capture; no stale overlay or mixed frames; one selection at a time |

The first four cases can supply data for choosing the native rendering
and coordinate conversion policy. The remaining cases concern real
interactive selection and cannot be certified by this probe. The test
process's permission is separate from authorization of the signed Volo
app; the latter remains a release acceptance gate. No physical result
is asserted until the fixture is actually run.

## Source of truth

The minimum OS lives in:

```text
src-tauri/tauri.conf.json
└─ bundle.macOS.minimumSystemVersion = 26.0
```

Tauri uses this value for the application's `LSMinimumSystemVersion` and the macOS deployment target during bundling.

The macOS release workflow additionally sets:

```text
MACOSX_DEPLOYMENT_TARGET=26.0
target=aarch64-apple-darwin
runner=macos-26
```

This makes the release contract explicit even if runner defaults change later.

## CI contract

`.github/workflows/macos-26-baseline.yml` builds a real `.app` on the macOS 26 arm64 runner and verifies:

1. the runner architecture is `arm64`;
2. `Info.plist -> LSMinimumSystemVersion` is exactly `26.0`;
3. the main Mach-O executable contains only `arm64`.

The native notification smoke also runs on `macos-26` so the minimum supported runtime is exercised directly.

## Release trust contract

Official macOS release artifacts are fail-closed:

```text
Developer ID Application certificate
  -> codesign
  -> Apple notarization
  -> stapled ticket
  -> Gatekeeper assessment
  -> draft GitHub Release
```

The trusted release gate runs on a developer Apple Silicon Mac, not in GitHub Actions. `pnpm release:mac` validates the local Developer ID identity and App Store Connect API credentials, lets Tauri sign/notarize the arm64 build, then validates the resulting `.app` directly and again from the mounted DMG. An unsigned or unnotarized macOS artifact is not considered a releasable Volo build.

The updater signature remains independent from Apple code signing:

```text
TAURI_SIGNING_PRIVATE_KEY  -> updater authenticity
Developer ID + notarization -> macOS platform trust
```

For #52, Apple platform trust is enforced locally. GitHub Actions intentionally does not receive Apple certificate/private-key material and does not build the official macOS DMG.

## Local release builds

The Developer ID certificate/private key lives in macOS Keychain. The App Store Connect `.p8` stays outside the repository, with only its issuer/key/path referenced from `~/.config/volo/release.env`.

```bash
pnpm release:mac:preflight
pnpm release:mac
pnpm release:mac:verify
```

The release script requires an Apple Silicon Mac running macOS 26+, sets `MACOSX_DEPLOYMENT_TARGET=26.0`, auto-discovers a valid Developer ID identity when one is not explicitly configured, validates `notarytool` credentials, and emits a local verification receipt.

The repository release helper rejects Intel macOS release builds.

## Modernization sequence

This baseline is the first step of the macOS 26+ modernization track:

```text
#51 platform baseline
 -> #52 Developer ID signing + notarization
 -> #53 objc2 native-layer consolidation
 -> #54 remove open/sips subprocesses
 -> #55 ScreenCaptureKit
 -> #56 notification callback hardening
 -> #57 macOS 26 / macOS 27 SDK platform gate
 -> #58 macOS 26+ freeze
```

#52 establishes the signing/notarization release contract as a local trusted gate. Subsequent modernization work must preserve it; neither local tooling nor any future CI migration may silently fall back to ad-hoc or unsigned distribution.
