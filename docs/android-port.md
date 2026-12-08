# Native Android app (opencode-rune) — port notes

Goal: an installable Android app built with Rune (the same GPU/render stack as
`opencode-rune`), not Electron and not a WebView.

## Architecture decision

Porting `opencode-desktop` wholesale is the wrong first move. Its native half is gated with
`cfg(not(target_arch = "wasm32"))`, which includes Android — **1129 gates across 174 files**, and
it also pulls CEF, the updater, Office previews, native dialogs and a tab/pane desktop shell that
makes no sense on a phone.

Instead the app is built from the crates explicitly designed to be embedded:

- `opencode-kit` — HTTP/SSE client and session model (works on Android: pure Rust + ureq/rustls).
- `session-view` — the transcript timeline, documented for embedding in another Rune app
  (`crates/session-view/examples/read_only.rs`).
- `rune` + `rune-theme-opencode` — rendering and theme.

That keeps the shared core (tokens, transcript parts, diffs, markdown) without the desktop shell,
and the app's own phone UI is small enough to own.

## Status

| Piece | State |
| --- | --- |
| `apps/android` cdylib + manifest | done |
| Rune `android_main!`, safe area, keyboard insets | done |
| Server field, connect, session list over real HTTP | done (phase 2) |
| Background fetch + wake via `AppHandle::update_if` | done |
| Transcript timeline (`session-view`) | phase 3 |
| Composer / send prompt / permissions | phase 3 |
| Polished phones UI, share, deep links, release signing | phase 4 |
| Bundled OpenCode server | **no**: the app is a client |

Every Rune API used was checked against Rune's source: `android_main!`, `App::new`/`init`/
`handle`, `AppHandle::update_if`, `rune::task::spawn`, `text_input`, `TextEdit`, `El::on_press`,
and the `tok` theme fields come from `examples/android-hello`.

## Build

Local (SDK + NDK + `kotlinc` + JDK + Rust target):

```sh
rustup target add aarch64-linux-android
scripts/android-build.sh --abi arm64-v8a
# target/android/opencode-android/arm64-v8a/opencode-android-arm64-v8a.apk
```

CI: `.github/workflows/android.yml` builds and uploads the arm64 APK. It fetches Rune's Kotlin
host at the exact revision pinned in `Cargo.toml`; keep that pin equal to the workspace pin.
`apps/android` depends on `rune` through `workspace = true` on purpose: a second Rune entry with a
different feature set compiles the crate twice and the linker rejects the duplicate
`android_main` symbol.

This machine cannot compile it (no `cargo`, 7.5 GB RAM), so CI/another machine is the build path.

## Server

The client needs a reachable OpenCode server:

- `opencode serve` on a PC, then `http://<lan-ip>:4096`.
- Or in Termux on the phone, `http://127.0.0.1:4096`.
- Embedding the server is not planned: it is a Bun binary with no Android target, and a bundled
  proot/rootfs is fragile and store-hostile.

Password-protected servers: the client sends `Authorization`, same as the web page.

## Constraints

- Rune Android host: minSdk 26, `arm64-v8a`/`x86_64`.
- No emulator in CI; the APK is verified by installing on a phone.
- Desktop-only features (CEF browser pane, Office previews, updater, native terminal, dictation)
  are out of scope for the phone app.
