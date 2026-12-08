//! OpenCode (Rune) native Android app.
//!
//! Self-contained: the app ships the OpenCode server (Alpine rootfs + the official `opencode`
//! binary, see `runtime.rs`), boots it on 127.0.0.1 in the background, and talks to it over HTTP
//! with `opencode-kit` — the same client the desktop app uses. No PC, no Termux, no URL to type.
//!
//! The session screen (`session.rs`) embeds the same `session-view` timeline, composer and
//! permission/question docks the desktop app draws.

#![forbid(unsafe_code)]

mod providers;
mod runtime;
mod session;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rune::tok::{self, type_};
use rune::{App, AppHandle, AppSpec, Cx, El, TextEdit, col, el, row, text};
use rune_knobs::Knobs;
use session_view::ViewState;

const MAX_ROWS: usize = 50;

pub(crate) use opencode_kit::model::SessionInfo;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    List,
    Session { id: String, title: String },
    Providers,
    Connect { id: String, name: String },
    Rename { id: String },
    Actions { id: String, title: String },
}

pub struct State {
    pub(crate) handle: Option<AppHandle<State>>,
    booting: bool,
    pub(crate) ready: bool,
    status: String,
    error: Option<String>,
    busy: bool,
    pub(crate) sessions: Vec<SessionInfo>,
    pub(crate) screen: Screen,
    /// Live transcripts, one per visited session (kept when going back to the list).
    pub(crate) transcripts: HashMap<String, opencode_kit::model::Transcript>,
    /// Prompts sent from this phone that the server hasn't echoed yet.
    pub(crate) local: HashMap<String, Vec<opencode_kit::model::Message>>,
    /// Permission requests and forms waiting on the open session.
    pub(crate) pending: Vec<opencode_kit::model::Pending>,
    pub(crate) load_errors: HashMap<String, String>,
    pub(crate) view: ViewState,
    pub(crate) knobs: Knobs,
    pub(crate) edit: TextEdit,
    pub(crate) dock: session_view::dock::Dock,
    pub(crate) clock: f64,
    pub(crate) now_ms: i64,
    pub(crate) width: f32,
    pub(crate) width_dirty: bool,
    pub(crate) poll: Option<Arc<AtomicBool>>,
    pub(crate) send_error: Option<String>,
    pub(crate) replying: HashSet<String>,
    /// The composer's agent/model pickers (providers, models, agents from the bundled server).
    pub(crate) pickers: session_view::pickers::Pickers,
    /// Provider integrations, for the Connect screen.
    pub(crate) providers: Vec<providers::ProviderRow>,
    /// Files and pictures picked for the next prompt (the composer's attachment chips).
    pub(crate) attachments: Vec<opencode_kit::model::Attachment>,
    /// When the list last read the session index, for its slow background refresh.
    pub(crate) list_refreshed: i64,
    /// A session whose Delete was tapped once; the next tap confirms.
    pub(crate) delete_confirm: Option<String>,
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
            screen: Screen::List,
            transcripts: HashMap::new(),
            local: HashMap::new(),
            pending: Vec::new(),
            load_errors: HashMap::new(),
            view: ViewState::default(),
            knobs: Knobs::default(),
            edit: TextEdit::new(""),
            dock: session_view::dock::Dock::default(),
            clock: 0.0,
            now_ms: session::now_ms(),
            width: 360.0,
            width_dirty: false,
            poll: None,
            send_error: None,
            replying: HashSet::new(),
            pickers: session_view::pickers::Pickers::default(),
            providers: Vec::new(),
            attachments: Vec::new(),
            list_refreshed: 0,
            delete_confirm: None,
        }
    }
}

/// The server's session index (`parentID=null` keeps subagent sessions out), flattened to
/// `(id, title)`. Same path Desktop's home list uses.
pub(crate) fn fetch_sessions() -> Result<Vec<SessionInfo>, String> {
    let server = runtime::server().ok_or("the bundled server has no password yet")?;
    let body = server
        .get("/api/session?parentID=null&archived=false&order=desc&limit=50")
        .map_err(|e| e.to_string())?;
    Ok(opencode_kit::model::parse_sessions(&body)
        .into_iter()
        .take(MAX_ROWS)
        .collect())
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    if !s.ready {
        return boot_page(s, cx);
    }
    match &s.screen {
        Screen::Session { .. } => session::page(s, cx),
        Screen::Providers | Screen::Connect { .. } => providers::page(s, cx),
        Screen::Rename { .. } => session::rename_page(s, cx),
        Screen::Actions { .. } => session::actions_page(s, cx),
        Screen::List => list_page(s, cx),
    }
}

fn boot_page(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let [top, right, bottom, left] = cx.safe_area();
    let mut page = col()
        .w_full()
        .h_full()
        .pt(20.0 + top)
        .pr(18.0 + right)
        .pb(20.0 + bottom.max(cx.keyboard_inset()))
        .pl(18.0 + left)
        .gap(12.0)
        .fill(t.bg)
        .child(text("OpenCode").font(type_::TITLE).color(t.text))
        .child(
            text("Runs on this phone — no server to set up.")
                .font(type_::BODY)
                .color(t.text_secondary),
        )
        .child(text(s.status.clone()).font(type_::BODY).color(t.text));
    if let Some(err) = &s.error {
        page = page
            .child(text(err.clone()).font(type_::BODY).color(t.text_secondary))
            .child(button("Try again", dark, |s: &mut State| start_boot(s)));
    }
    page
}

fn list_page(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let [top, right, bottom, left] = cx.safe_area();
    let mut page = col()
        .w_full()
        .h_full()
        .pt(20.0 + top)
        .pr(18.0 + right)
        .pb(20.0 + bottom.max(cx.keyboard_inset()))
        .pl(18.0 + left)
        .gap(12.0)
        .fill(t.bg)
        .child(text("Sessions").font(type_::TITLE).color(t.text))
        .child(
            text("On this device · 127.0.0.1:18888")
                .font(type_::BODY)
                .color(t.text_secondary),
        )
        .child(
            row()
                .gap(8.0)
                .child(button(
                    if s.busy { "Refreshing…" } else { "Refresh" },
                    dark,
                    refresh,
                ))
                .child(button("New session", dark, new_session)),
        )
        .child(
            row()
                .gap(8.0)
                .child(button("Providers", dark, providers::load))
                .child(button("Restart server", dark, restart)),
        );

    if s.busy && s.sessions.is_empty() {
        page = page.child(text("Loading…").font(type_::BODY).color(t.text_secondary));
    } else if let Some(err) = &s.error {
        page = page
            .child(text(err.clone()).font(type_::BODY).color(t.text))
            .child(button("Try again", dark, refresh));
    } else if s.sessions.is_empty() {
        page = page.child(
            text("No sessions yet. Start one with New session.")
                .font(type_::BODY)
                .color(t.text_secondary),
        );
    }
    let mut rows = col()
        .key("session-rows")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    for info in s.sessions.clone() {
        let title = if info.title.is_empty() { "Untitled".to_owned() } else { info.title };
        let row_title = title.clone();
        let row = el()
            .w_full()
            .padding(14.0)
            .radius(10.0)
            .fill(t.card)
            .on_press(move |s: &mut State| session::open(s, info.id.clone(), row_title.clone()))
            .child(text(title).font(type_::BODY).color(t.text));
        rows = rows.child(row);
    }
    page.child(rows)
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
            booted(s, result);
            true
        });
    });
    if spawned.is_err() {
        s.booting = false;
        s.error = Some("Could not start the boot task.".into());
    }
}

/// Lands a boot's outcome: ready with a session list, or the error a retry can act on.
fn booted(s: &mut State, result: Result<(), String>) {
    s.booting = false;
    match result {
        Ok(()) => {
            s.ready = true;
            s.error = None;
            s.status = "Server ready".into();
            refresh(s);
            session::load_catalog(s);
        }
        Err(e) => {
            s.ready = false;
            s.status = "Could not start the bundled server.".into();
            s.error = Some(e);
        }
    }
}

/// Kills and boots the bundled server again; the list's escape hatch for a hung server.
fn restart(s: &mut State) {
    if s.booting || s.busy {
        return;
    }
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.booting = true;
    s.ready = false;
    s.error = None;
    s.status = "Restarting the bundled server…".into();
    let spawned = rune::task::spawn("android-restart", move || {
        runtime::stop();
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
            booted(s, result);
            true
        });
    });
    if spawned.is_err() {
        s.booting = false;
        s.error = Some("Could not start the restart task.".into());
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
                server
                    .create_session(runtime::WORKSPACE)
                    .map_err(|e| e.to_string())
            });
        handle.update_if(move |s: &mut State, _| {
            s.busy = false;
            match result {
                Ok(info) => {
                    let title = if info.title.trim().is_empty() {
                        "New session".to_owned()
                    } else {
                        info.title.clone()
                    };
                    session::open(s, info.id, title);
                    refresh_sessions(s);
                }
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

pub(crate) fn refresh_sessions(s: &mut State) {
    if s.busy {
        return;
    }
    s.list_refreshed = s.now_ms;
    let Some(handle) = s.handle.clone() else {
        s.error = Some("The app is still starting; try again.".into());
        return;
    };
    s.busy = true;
    let spawned = rune::task::spawn("android-sessions", move || {
        // A dead bundled server (reaped under memory pressure) is restarted once, then read.
        let result = fetch_sessions().or_else(|e| {
            runtime::ensure_running().map_err(|boot| format!("{e}; restart failed: {boot}"))?;
            fetch_sessions()
        });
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

fn refresh(s: &mut State) {
    s.error = None;
    refresh_sessions(s);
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
    let spec = AppSpec {
        setup: Some(session::setup),
        poll: Some(session::poll),
        on_key: Some(session::on_key),
        ..spec
    };
    let app = App::new(spec);
    let handle = app.handle();
    app.init(move || {
        let mut state = State {
            handle: Some(handle),
            ..State::default()
        };
        start_boot(&mut state);
        state
    })
    .run();
}

rune::android_main!(start);
