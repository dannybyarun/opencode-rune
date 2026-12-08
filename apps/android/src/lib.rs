//! OpenCode (Rune) native Android client.
//!
//! A phone-first shell: connect to an OpenCode server, list its sessions, open one. It talks to
//! the server over HTTP with `opencode-kit`, the same client the desktop app uses, and renders
//! with Rune.
//!
//! Phase 2 (this file): real network work off the UI thread, session list, error/empty/loading
//! states. The transcript/composer (the `session-view` timeline) is phase 3; the session screen
//! currently shows the selected id.
//!
//! There is no bundled server: run `opencode serve` on a computer (or in Termux) and enter its
//! URL. See `docs/android-port.md`.

#![forbid(unsafe_code)]

use rune::tok::{self, type_};
use rune::{App, AppHandle, AppSpec, Cx, El, TextEdit, col, el, text, text_input};

const DEFAULT_SERVER: &str = "http://127.0.0.1:4096";
/// The list shows the most recent sessions; phones scroll in phase 3.
const MAX_ROWS: usize = 12;

type SessionRow = (String, String); // (id, title)

struct State {
    server: TextEdit,
    handle: Option<AppHandle<State>>,
    busy: bool,
    error: Option<String>,
    connected: bool,
    sessions: Vec<SessionRow>,
    open: Option<SessionRow>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            server: TextEdit::new(DEFAULT_SERVER),
            handle: None,
            busy: false,
            error: None,
            connected: false,
            sessions: Vec::new(),
            open: None,
        }
    }
}

/// `GET /session`, flattened to `(id, title)`. Newer servers answer `{ "data": [...] }`; older
/// ones the bare array.
fn fetch_sessions(base: &str) -> Result<Vec<SessionRow>, String> {
    let server = opencode_kit::client::Server::new(base);
    let body = server.get("/session").map_err(|e| e.to_string())?;
    let list = body.get("data").unwrap_or(&body).as_array().cloned().unwrap_or_default();
    Ok(list
        .iter()
        .filter_map(|s| {
            let id = s.get("id")?.as_str()?.to_owned();
            let title = s.get("title").and_then(|t| t.as_str()).filter(|t| !t.is_empty()).unwrap_or("Untitled").to_owned();
            Some((id, title))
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

    if let Some((id, title)) = &s.open {
        page = page
            .child(text(title.clone()).font(type_::TITLE).color(t.text))
            .child(text(format!("Session {id}")).font(type_::BODY).color(t.text_secondary))
            .child(
                text("Transcript and composer land in phase 3; the client and its session list work now.")
                    .font(type_::BODY)
                    .color(t.text_secondary),
            )
            .child(back_button("Sessions", dark, |s: &mut State| s.open = None));
        return page;
    }

    if s.connected {
        page = page
            .child(
                row_header(dark, &s.server.text, move |s: &mut State| {
                    s.connected = false;
                    s.error = None;
                    s.sessions.clear();
                }),
            );
        if s.busy {
            page = page.child(text("Loading…").font(type_::BODY).color(t.text_secondary));
        } else if let Some(err) = &s.error {
            page = page
                .child(text(err.clone()).font(type_::BODY).color(t.text))
                .child(back_button("Try again", dark, |s: &mut State| {
                    s.connected = false;
                }));
        } else if s.sessions.is_empty() {
            page = page.child(text("No sessions on this server yet.").font(type_::BODY).color(t.text_secondary));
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
        return page;
    }

    let title = text("OpenCode").font(type_::TITLE).color(t.text);
    let hint = text("Enter an OpenCode server. Run `opencode serve` on a computer, then use its address.")
        .font(type_::BODY)
        .color(t.text_secondary);

    let field = text_input(&s.server, type_::BODY)
        .key("server")
        .label("Server URL")
        .placeholder(DEFAULT_SERVER, t.text_secondary)
        .color(t.text)
        .w_full()
        .h(44.0)
        .padding(12.0)
        .radius(10.0)
        .fill(t.card)
        .on_edit(|s: &mut State| &mut s.server);

    let connect = el()
        .key("connect")
        .role("button")
        .label("Connect")
        .focusable(true)
        .w_full()
        .h(44.0)
        .center()
        .radius(10.0)
        .fill(tok::accent(0, dark))
        .on_press(connect)
        .child(text(if s.busy { "Connecting…" } else { "Connect" }).font(type_::BODY).color(t.knob));

    page = page.child(title).child(hint).child(field).child(connect);
    if let Some(err) = &s.error {
        page = page.child(text(err.clone()).font(type_::BODY).color(t.text_secondary));
    }
    page
}

fn connect(s: &mut State) {
    if s.busy {
        return;
    }
    let url = s.server.text.trim().to_owned();
    if !url.starts_with("http://") && !url.starts_with("https://") {
        s.error = Some("The server address must start with http:// or https://.".into());
        return;
    }
    let Some(handle) = s.handle.clone() else {
        s.error = Some("The app is still starting; try again.".into());
        return;
    };
    s.busy = true;
    s.error = None;
    let spawned = rune::task::spawn("android-sessions", move || {
        let result = fetch_sessions(&url);
        handle.update_if(move |s: &mut State, _| {
            s.busy = false;
            match result {
                Ok(rows) => {
                    s.connected = true;
                    s.sessions = rows;
                    s.error = None;
                }
                Err(e) => s.error = Some(format!("Could not reach {url}: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.busy = false;
        s.error = Some("Could not start the network task.".into());
    }
}

fn back_button(label: &'static str, dark: bool, on_press: impl Fn(&mut State) + 'static) -> El {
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

fn row_header(dark: bool, server: &str, change: impl Fn(&mut State) + 'static) -> El {
    let t = tok::theme(dark);
    let host = server.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_owned();
    col()
        .w_full()
        .gap(10.0)
        .child(text("Sessions").font(type_::TITLE).color(t.text))
        .child(text(host).font(type_::BODY).color(t.text_secondary))
        .child(back_button("Change server", dark, change))
}

pub fn start() {
    let spec = AppSpec::new("OpenCode", (360.0, 800.0), State::default, view);
    let app = App::new(spec);
    let handle = app.handle();
    app.init(move || State { handle: Some(handle), ..State::default() }).run();
}

rune::android_main!(start);
