# Automatic iPhone screen setup

On iOS 27 and later, connect the device over USB, unlock it, trust the computer and enable **Developer Mode** under **Settings → Privacy & Security**. Keep the phone connected while OpenDevice shows **Preparing iPhone…**. The next step is live video. The iOS 15–26 runner is unchanged.

## When setup runs

Listing a device does not install an image. The host checks for `com.apple.coredevice.displayservice` when a screen session starts. The screen dimensions come from a different service and can be available without video. A working display service skips image setup, even if iOS temporarily blocks capture during a call.

When that service is missing, the host checks the installed image list and the phone's installation capabilities. It requests a signed ticket before making any change and checks for the display service again. If needed, OpenDevice may replace a legacy personalized mount, a pre-27 developer image or a stale registration of the supported image. Replacement can interrupt other developer tools on that phone. OpenDevice preserves a mounted current image and avoids downgrading a newer registered image. It opens a new tunnel after setup to discover the new services.

## Network and storage

- The host downloads build **27C47** (DDI **27.3.47.0**) over HTTPS from a [specific DeveloperDiskImage revision](https://github.com/doronz88/DeveloperDiskImage/tree/d35005adb77a9912fcacda65873cd7f08fb72f7f/PersonalizedImages/Xcode_iOS_DDI_Cryptex). Requests use fixed filenames and contain no device identifiers. All five files have pinned sizes and SHA-256 digests, checked again when read from the per-user cache. The DDI is not bundled in the app.
- The host requests an Apple signing ticket for each installation over HTTPS at `gs.apple.com`. This sends the chip identifier and ECID, nonce, image metadata and personalization parameters to Apple. The host does not save the ticket or nonce to the image cache. The [Apple Inc. Root certificate](https://www.apple.com/certificateauthority/) is scoped to this connection.
- Cache paths are `~/Library/Application Support/landevicefarm/ddi/27C47` on macOS, `%LOCALAPPDATA%\landevicefarm\ddi\27C47` on Windows, and `$XDG_DATA_HOME/landevicefarm/ddi/27C47` on Linux (default `~/.local/share/landevicefarm/ddi/27C47`).

## Troubleshooting

If setup fails, read the message on the device tile and press **Retry**. OpenDevice also retries automatically. Check USB trust, Developer Mode and internet access to `raw.githubusercontent.com` and `gs.apple.com`. If the installed image is current but the display service remains unavailable, restart the phone, unlock it and retry. If Apple stops signing the pinned build, OpenDevice will need an updated image pin.

## Developer tests

Run `cargo test --workspace --locked` for the hardware-free tests. For the optional tests below, attach exactly one trusted, unlocked iOS 27 test phone. Run one at a time. The first command only reads device status. The second contacts GitHub and Apple. The third starts an actual screen session and can install the image. It checks for video without saving frames.

```sh
cargo test -p device-farm-agent --lib usb_ddi_status -- --ignored --nocapture
cargo test -p device-farm-agent --lib usb_ddi_preflight -- --ignored --nocapture
cargo test -p device-farm-agent --lib usb_auto_display -- --ignored --nocapture
```

To test a clean installation on a dedicated test phone, set `OD_TEST_REINSTALL_DDI=1` only for the third command. This interrupts developer sessions and removes **27.3.47.0** after a signing preflight, then tests automatic installation. If installation is interrupted, run the third command without that variable to retry.
