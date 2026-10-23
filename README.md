# rumi

A multi-client chat room. One machine runs the hub. Desktop clients can attach a local Copilot and own the workspace. Other clients only chat.

The wire format and the chat TCP client live in `rumi-core`. The `rumi` binary (hub and TUI) uses that crate.

A frame is a 4-byte little-endian length prefix plus one JSON object tagged with `t` (`ClientMsg`, `ServerMsg`, `Hist`, `Phase`, `Scope`).

## Desktop

```sh
cargo build --release
./target/release/rumi serve --host 0.0.0.0 --port 8787 --token secret
```

On the Mac that should run Copilot and apply edits, join with `--edit` (the default):

```sh
rumi --host 127.0.0.1 --port 8787 --token secret --edit
```

## Phone

A Pixel (or any Android phone) on the same LAN can join as chat-only: `agent = false`, `editor = false`. It does not run Copilot. See [mobile/android/README.md](mobile/android/README.md).

The installable APK is built by the **Android APK** GitHub Actions workflow. After a green run, download it from that run’s **Artifacts** section (`rumi-apk` → `rumi.apk`). Details, including how to add `SIGNING_*` secrets, are in the Android README.
