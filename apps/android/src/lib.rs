//! OpenCode (Rune) native Android app.
//!
//! Self-contained: the app ships the OpenCode server (Alpine rootfs + the official `opencode`
//! binary, see `runtime.rs`), boots it on 127.0.0.1 in the background, and talks to it over HTTP
//! with `opencode-kit` — the same client the desktop app uses. No PC, no Termux, no URL to type.
//!
//! Phase 3 (next): the `session-view` transcript and composer. The session screen still shows the
//! selected id.

#![forbid(unsafe_code)]

mod runtime;

use rune::tok::{self, type_};
use rune::{App, AppHandle, AppSpec, Cx, El, col, el, text};

const MAX_ROWS: usize = 12;

type SessionRow = (String, String); // (id, title)

struct State {
    handle: Option<AppHandle<State>>,
    booting: bool,
    ready: bool,
    status: String,
    error: Option<String>,
    busy: bool,
    sessions: Vec<SessionRow>,
    open: Option<SessionRow>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            handle: None,
            booting: false,
            ready: false,
            status: "Starting…".into(),
            error: None,
            busy: false,
            sessions: Vec::new(),
            open: None,
        }
    }
}

/// The server's session index (`parentID=null` keeps subagent sessions out), flattened to
/// `(id, title)`. Same path Desktop's home list uses.
fn fetch_sessions() -> Result<Vec<SessionRow>, String> {
    let server = runtime::server().ok_or("the bundled server has no password yet")?;
    let body = server
        .get("/api/session?parentID=null&archived=false&order=desc&limit=50")
        .map_err(|e| e.to_string())?;
    Ok(opencode_kit::model::parse_sessions(&body)
        .into_iter()
        .map(|s| {
            let title = if s.title.is_empty() { "Untitled".to_owned() } else { s.title };
            (s.id, title)
        })
        .take(MAX_ROWS)
        .collect())
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let [top, right, bottom, left] = cx.safe_area();
    let bottom_pad = bottom.max(cx.keyboard_inset());

    let mut page = col()
        .w_full()
        .h_full()
        .pt(20.0 + top)
        .pr(18.0 + right)
        .pb(20.0 + bottom_pad)
        .pl(18.0 + left)
        .gap(12.0)
        .fill(t.bg);

    if !s.ready {
        page = page
            .child(text("OpenCode").font(type_::TITLE).color(t.text))
            .child(text("Runs on this phone — no server to set up.").font(type_::BODY).color(t.text_secondary))
            .child(text(s.status.clone()).font(type_::BODY).color(t.text));
        if let Some(err) = &s.error {
            page = page
                .child(text(err.clone()).font(type_::BODY).color(t.text_secondary))
                .child(button("Try again", dark, |s: &mut State| start_boot(s)));
        }
        return page;
    }

    if let Some((id, title)) = &s.open {
        page = page
            .child(text(title.clone()).font(type_::TITLE).color(t.text))
            .child(text(format!("Session {id}")).font(type_::BODY).color(t.text_secondary))
            .child(
                text("Transcript and composer land in phase 3; the bundled server and the session list work now.")
                    .font(type_::BODY)
                    .color(t.text_secondary),
            )
            .child(button("Sessions", dark, |s: &mut State| s.open = None));
        return page;
    }

    page = page
        .child(text("Sessions").font(type_::TITLE).color(t.text))
        .child(text("On this device · 127.0.0.1:18888").font(type_::BODY).color(t.text_secondary))
        .child(button(if s.busy { "Refreshing…" } else { "Refresh" }, dark, refresh))
        .child(button("New session", dark, new_session));

    if s.busy {
        page = page.child(text("Loading…").font(type_::BODY).color(t.text_secondary));
    } else if let Some(err) = &s.error {
        page = page
            .child(text(err.clone()).font(type_::BODY).color(t.text))
            .child(button("Try again", dark, refresh));
    } else if s.sessions.is_empty() {
        page = page.child(text("No sessions yet.").font(type_::BODY).color(t.text_secondary));
    } else {
        for (id, title) in s.sessions.clone() {
            let pressed = (id.clone(), title.clone());
            let row = el()
                .w_full()
                .padding(12.0)
                .radius(10.0)
                .fill(t.card)
                .on_press(move |s: &mut State| s.open = Some(pressed.clone()))
                .child(text(title).font(type_::BODY).color(t.text));
            page = page.child(row);
        }
    }
    page
}

/// The bundled server is already running from an earlier app process: reuse it.
fn start_boot(s: &mut State) {
    if s.booting {
        return;
    }
    let Some(handle) = s.handle.clone() else {
        s.error = Some("The app is still starting; try again.".into());
        return;
    };
    s.booting = true;
    s.error = None;
    s.status = "Preparing…".into();
    let spawned = rune::task::spawn("android-boot", move || {
        let reporter = handle.clone();
        let result = runtime::boot(move |msg| {
            let msg = msg.to_owned();
            reporter.update_if(move |s: &mut State, _| {
                if s.status == msg {
                    return false;
                }
                s.status = msg.clone();
                true
            });
        });
        handle.update_if(move |s: &mut State, _| {
            s.booting = false;
            match result {
                Ok(()) => {
                    s.ready = true;
                    s.error = None;
                    s.status = "Server ready".into();
                    refresh(s);
                }
                Err(e) => {
                    s.ready = false;
                    s.status = "Could not start the bundled server.".into();
                    s.error = Some(e);
                }
            }
            true
        });
    });
    if spawned.is_err() {
        s.booting = false;
        s.error = Some("Could not start the boot task.".into());
    }
}

fn new_session(s: &mut State) {
    if s.busy {
        return;
    }
    let Some(handle) = s.handle.clone() else {
        s.error = Some("The app is still starting; try again.".into());
        return;
    };
    s.busy = true;
    s.error = None;
    let spawned = rune::task::spawn("android-new-session", move || {
        let result = runtime::server()
            .ok_or_else(|| "the bundled server has no password yet".to_owned())
            .and_then(|server| {
                server.create_session(runtime::WORKSPACE).map_err(|e| e.to_string())
            });
        handle.update_if(move |s: &mut State, _| {
            s.busy = false;
            match result {
                Ok(info) => s.open = Some((info.id, info.title)),
                Err(e) => s.error = Some(format!("Could not create a session: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.busy = false;
        s.error = Some("Could not start the network task.".into());
    }
}

fn refresh(s: &mut State) {
    if s.busy {
        return;
    }
    let Some(handle) = s.handle.clone() else {
        s.error = Some("The app is still starting; try again.".into());
        return;
    };
    s.busy = true;
    s.error = None;
    let spawned = rune::task::spawn("android-sessions", move || {
        let result = fetch_sessions();
        handle.update_if(move |s: &mut State, _| {
            s.busy = false;
            match result {
                Ok(rows) => {
                    s.sessions = rows;
                    s.error = None;
                }
                Err(e) => s.error = Some(format!("Could not reach the bundled server: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.busy = false;
        s.error = Some("Could not start the network task.".into());
    }
}

fn button(label: &'static str, dark: bool, on_press: impl Fn(&mut State) + 'static) -> El {
    let t = tok::theme(dark);
    el()
        .role("button")
        .label(label)
        .focusable(true)
        .h(40.0)
        .padding(12.0)
        .radius(10.0)
        .fill(t.card)
        .on_press(on_press)
        .child(text(label).font(type_::BODY).color(t.text))
}

pub fn start() {
    let spec = AppSpec::new("OpenCode", (360.0, 800.0), State::default, view);
    let app = App::new(spec);
    let handle = app.handle();
    app.init(move || {
        let mut state = State { handle: Some(handle), ..State::default() };
        start_boot(&mut state);
        state
    })
    .run();
}

rune::android_main!(start);
