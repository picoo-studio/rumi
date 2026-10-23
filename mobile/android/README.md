# rumi for Android

Jetpack Compose chat client for a rumi hub. It speaks the existing protocol (4-byte little-endian length prefix, then a JSON object tagged with `t`). It does not speak a new one, and it does not run Copilot.

The phone joins with `agent = false` and `editor = false`. Copilot and edit stay on the Mac `rumi --edit` client. Turn on **Ask**, tap that Mac in the presence list (it shows up as a copilot), and Send. The hub hands the job to the desktop client. This app only renders the room: messages, and `Prog` phases `thinking`, `streaming`, `replace`, `note`, `pulse`, `done`, and `error`.

The hub does not fan `streaming` or `replace` out to other clients today. The transcript still applies those phases when a frame arrives. What you will see from a current hub is `thinking`, `note`, `pulse`, and `done`.

## Run against a Mac on the same LAN

On the Mac, listen on every interface. `127.0.0.1` is not reachable from the phone.

```sh
rumi serve --host 0.0.0.0 --port 8787 --token secret
```

Leave a desktop client in the room if you want Ask to reach Copilot:

```sh
rumi --edit --port 8787 --token secret
```

Find the Mac's LAN address (`ipconfig getifaddr en0`, often `192.168.x.x`). In the Android app:

1. Host: that address
2. Port: `8787`
3. Token: `secret` (empty if you omitted `--token`)
4. Name: 1–24 characters, no spaces or `/`, not `rumi`

Open the app, Connect, type, Send. Your name shows up in the desktop room. Presence lists peers; names with a copilot can be picked when Ask is on.

The hub is plain TCP, not TLS. Keep the port on the LAN. The token is the shared secret. Allow inbound TCP 8787 on the Mac firewall if the phone cannot connect.

## Download the APK

GitHub Actions builds the APK. You do not need Gradle or Android Studio.

1. Open this repo on GitHub and go to **Actions**.
2. If that page says Actions is disabled, enable it under **Settings → Actions → General** (allow actions for this repository), then come back to **Actions**.
3. Open the **Android APK** workflow.
4. Open a green run. To start one yourself, use **Run workflow** (that is `workflow_dispatch`). That button appears after this workflow file is on the default branch. Pushes and pull requests that touch `mobile/android` or the workflow file also start a run.
5. On the run page, scroll to **Artifacts** and download **rumi-apk**.
6. Unzip it. Install `rumi.apk` on the phone. Android will ask you to allow installs from your browser or files app.

The artifact is kept for 30 days.

Pushing a `v*` tag (for example `v0.1.0`) on a commit that changes the Android app or this workflow also runs the build and attaches `rumi.apk` to that GitHub Release. If a tag push does not start a run, use **Run workflow** on the tag, or push the tag together with a commit that touches `mobile/android`.

## Signing

The workflow runs `:app:assembleRelease`.

If these Actions secrets are all set (repo **Settings → Secrets and variables → Actions**), the APK is signed with your release key:

| Secret | Value |
| --- | --- |
| `SIGNING_KEYSTORE_BASE64` | `base64 -w0 release.keystore` (one line, no wrapping) |
| `SIGNING_STORE_PASSWORD` | keystore password |
| `SIGNING_KEY_ALIAS` | key alias |
| `SIGNING_KEY_PASSWORD` | key password |

Create a release keystore once and keep it private. Do not commit it.

```sh
keytool -genkeypair -v \
  -keystore release.keystore \
  -alias rumi \
  -keyalg RSA -keysize 2048 -validity 10000
base64 -w0 release.keystore
```

Paste the base64 output into `SIGNING_KEYSTORE_BASE64`, then re-run **Android APK**.

Until those secrets exist, the release APK is signed with the debug keystore committed at `mobile/android/keystore/ci-debug.keystore` (alias `androiddebugkey`, password `android`). That build installs and updates over older CI builds that used the same key. It is not a Play Store key. Switching from this debug signature to a production `SIGNING_*` key means uninstalling the app first. Android refuses an update whose certificate changed.

## Build locally

Open `mobile/android` in Android Studio (SDK 35), or:

```sh
cd mobile/android
./gradlew :protocol:test :app:assembleRelease
```

The release APK is `app/build/outputs/apk/release/app-release.apk`. `:protocol` is a plain Kotlin module: framing, message types, and the room transcript. `:app` is the Compose UI and the socket.

## UniFFI

The socket code is Kotlin on purpose. `rumi-core::client::Client` is the Rust client to bind later.

TODO: replace `HubSession` with UniFFI (or the same NDK `.so`) over `rumi_core::client::Client`. Keep join as `Join::chat` (`agent = false`, `editor = false`). Do not port Copilot into the app. The Kotlin types in `:protocol` already match the serde JSON, so the UI can stay when the transport swaps.
