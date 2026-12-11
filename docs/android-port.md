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
| Session list over real HTTP | done (phase 2) |
| Background fetch + wake via `AppHandle::update_if` | done |
| Bundled OpenCode server (Alpine rootfs + proot) | done (phase 3a) |
| Boot screen with progress, retry, log tail | done (phase 3a) |
| Transcript timeline (`session-view`, same widgets as desktop) | done (phase 3b) |
| Composer, send, stop/steer, permissions and question docks | done (phase 3b) |
| Auto-refresh while a turn streams (0.6 s), slower when idle | done (phase 3b) |
| Agent / model / effort pickers in the composer (shared `session-view::pickers`) | done (phase 3c) |
| Provider connect (API keys via `POST /api/integration/:id/connect/key`) | done (phase 3d, keys only) |
| File and image attachments (SAF picker → inline prompt files) | done (phase 3e) |
| Markdown pictures: workspace files via `/api/fs/read`, web images via `opencode-platform` | done (phase 3e) |
| Android Back: closes a picker, else leaves the screen | done (phase 3e) |
| Foreground service keeps the bundled server alive in the background | done (phase 3f) |
| Keep alive in background (foreground service) | phase 4 |
| Polished phones UI, share, deep links, release signing | phase 4 |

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

## Bundled server (open the app, it just runs)

The app carries its own server: an Alpine arm64 rootfs plus the official
`opencode-linux-arm64-musl` binary, started on `127.0.0.1:18888` through **proot**. No PC, no
Termux, no URL to type.

Why proot: an app targeting a modern SDK may not `exec` a binary from its data directory
(SELinux `app_data_file`), and `opencode` is a Bun/musl binary that would not run on bionic
anyway. proot is packaged as `libproot.so`, so the installer extracts it into
`nativeLibraryDir` where execution is allowed; it then maps the guest binaries (only read
permission needed) and fakes `/`, `/proc`, `/dev`.

`scripts/android-runtime.py` builds the two assets at CI time:

- `assets/opencode/base.tar` — Alpine minirootfs + git + libcurl closure + gcompat (the glibc
  shim the bundled pty module needs), ~32 MB.
- `assets/opencode/opencode-bin` — the opencode binary, kept outside the tar so a version bump
  only replaces that file, ~250 MB.
- `assets/opencode/proot/` and `lib/arm64-v8a/libproot*.so` — proot, its loader and termux deps.

The session screen is `apps/android/src/session.rs`: it implements the same
`session_view::TimelineHost`, `ComposerHost` and `DockHost` traits the desktop app implements, so
the phone draws the identical timeline rows, Markdown, tool cards, composer, permission cards and
question forms. A worker thread re-reads
`/api/session/:id/message` and the session's pending requests, and hands each change to the UI
thread (prompts are sent with their client id, so the optimistic bubble is replaced rather than
duplicated).

On first launch `apps/android/src/runtime.rs` extracts the tar into `files/opencode/rootfs`
(wiping it when the `base=` fingerprint changes), installs the binary, writes a resolver
config, and spawns:

```
libproot.so -0 -r rootfs -b projects:/workspace -b home:/root
            -b resolv.conf:/etc/resolv.conf -b /dev -b /proc -b /sys
            -w /workspace --kill-on-exit /bin/sh -c
  "LD_PRELOAD=/lib/libc.so.6:... opencode serve --port 18888 --hostname 127.0.0.1"
```

`files/opencode/` holds the container (`rootfs`), proot's libs, the guest `HOME` (`home/`, the
config and auth keys), the project directory (`projects/` = guest `/workspace`), `server.log`
and the extract fingerprints. `state`/`server.pid` let a restart reuse a running server or kill
a proot orphaned by a crash.

The APK is ~160 MB because the binary and rootfs ship inside it; that is the price of "open the
app and it works" with no download step. Only `arm64-v8a` is supported.

## Install on a phone

The CI artifact is a debug-signed `arm64-v8a` APK (`opencode-android-arm64-v8a.apk`); a copy of
the latest green build sits at `/sdcard/Ya/opencode-rune-selfhosted-arm64.apk`.

```
adb install -r opencode-android-arm64-v8a.apk
# or: open the file with the phone's file manager and allow install from that app
```

First launch extracts the Linux image (a minute or two on a phone), then shows the session list:

- **New session** creates one in the app's private workspace (guest `/workspace`, host
  `files/opencode/projects`); the composer's bottom row picks the agent and model.
- A fresh install's default `opencode` model has a free-usage limit. If a turn ends with
  "Free usage limit reached", open **Providers**, tap the provider you have an account with
  (`anthropic`, `openai`, …), paste its API key, then pick one of its models in the composer.
- Attachments go through the system document picker (images, PDFs, text); files are sent inline
  in the prompt (20 MB each).
- Back (or the header's `‹ Sessions`) dismisses a picker, then leaves the session. A foreground
  notification keeps the bundled server alive when the app is backgrounded; swiping the app from
  Recents stops it.
- `files/opencode/server.log` inside the app's data dir has the guest server's output; the list
  screen's **Try again** restarts a server that stopped answering.

## Constraints

- Rune Android host: minSdk 26, `arm64-v8a`/`x86_64` (the bundled server is arm64 only).
- `extractNativeLibs="true"` is required: proot must live in `nativeLibraryDir` to be executable.
- No emulator in CI; the APK is verified by installing on a phone.
- Desktop-only features (CEF browser pane, Office previews, updater, native terminal, dictation)
  are out of scope for the phone app.
