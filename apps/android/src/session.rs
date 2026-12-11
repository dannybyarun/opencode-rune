//! The session screen: the shared `session-view` timeline, its composer, and the permission and
//! question docks — the same widgets the desktop app draws, fed by the bundled server.
//!
//! The server is polled from a worker thread; every change lands in `State` through the app
//! handle, so the timeline rebuilds only when the transcript or a request actually moved.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opencode_kit::model::{Message, Pending, Transcript};
use rune::tok::{self, type_};
use rune::{Cx, El, TextEdit, Tx, TextStyle, col, el, row, text};
use rune_knobs::Knobs;
use session_view::composer::ComposerHost;
use session_view::dock::DockHost;
use session_view::pickers::{Effort, ModelAction, PickerHost, Selection};
use session_view::TimelineHost;

use crate::runtime;
use crate::{Screen, State};

/// How often an open session is re-read while it streams, and once it rests.
const POLL_LIVE: Duration = Duration::from_millis(600);
const POLL_REST: Duration = Duration::from_millis(2_000);
const MESSAGE_LIMIT: usize = 200;

const CAPTION: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0);

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// The server, or the reason there is none yet.
fn server() -> Result<opencode_kit::client::Server, String> {
    runtime::server().ok_or_else(|| "the bundled server has no password yet".to_owned())
}

/// Reads a session's newest messages and its open requests. The raw value is returned so the
/// change check stays cheap; parsing happens on the UI thread, where the model crate's
/// per-thread stores live.
fn fetch(id: &str) -> Result<(serde_json::Value, Vec<Pending>), String> {
    let server = server()?;
    let messages = server
        .get(&format!(
            "/api/session/{id}/message?limit={MESSAGE_LIMIT}&order=desc"
        ))
        .map_err(|e| e.to_string())?;
    Ok((messages, server.pending(id)))
}

fn stop_poll(s: &mut State) {
    if let Some(flag) = s.poll.take() {
        flag.store(false, Ordering::Relaxed);
    }
}

/// Whether the newest assistant step is still producing output, from the wire alone.
fn busy_raw(messages: &serde_json::Value) -> bool {
    messages["data"]
        .as_array()
        .and_then(|a| a.last())
        .is_some_and(|m| {
            m["type"].as_str() == Some("assistant") && m["time"]["completed"].is_null()
        })
}

/// The workspace the pickers list providers for, as a query value (`/workspace`).
fn location_query() -> String {
    let dir = runtime::WORKSPACE.replace('/', "%2F");
    format!("location%5Bdirectory%5D={dir}")
}

/// Reads the provider, model and agent lists the composer's pickers draw. The server has
/// them per directory; one read at boot is enough (providers rarely change).
pub(crate) fn load_catalog(s: &mut State) {
    let Some(handle) = s.handle.clone() else {
        return;
    };
    let _ = rune::task::spawn("android-catalog", move || {
        let result = server().map(|server| {
            let q = location_query();
            let get = |path: &str| server.get(&format!("{path}?{q}")).ok();
            (get("/api/provider"), get("/api/model"), get("/api/agent"), get("/api/config"))
        });
        if let Ok((providers, models, agents, config)) = result {
            handle.update_if(move |s: &mut State, _tx| {
                if let Some(v) = &providers {
                    s.pickers.load_providers(v);
                }
                if let Some(v) = &models {
                    s.pickers.load_models(v);
                }
                if let Some(v) = &agents {
                    s.pickers.load_agents(v);
                }
                if let Some(v) = &config {
                    s.pickers.load_config(v);
                }
                true
            });
        }
    });
}

/// Opens `id`: resets the per-session view state, draws the composer, and starts the poller.
pub(crate) fn open(s: &mut State, id: String, title: String) {
    stop_poll(s);
    s.screen = Screen::Session {
        id: id.clone(),
        title,
    };
    s.send_error = None;
    s.delete_confirm = None;
    s.edit = TextEdit::new("");
    s.attachments.clear();
    s.pending.clear();
    s.replying.clear();
    s.dock = session_view::dock::Dock::default();
    s.transcripts.entry(id.clone()).or_default().session = id.clone();
    s.local.remove(&id);
    s.load_errors.remove(&id);

    let Some(handle) = s.handle.clone() else {
        return;
    };
    let flag = Arc::new(AtomicBool::new(true));
    s.poll = Some(flag.clone());
    let poll_id = id.clone();
    let spawned = rune::task::spawn("android-session-poll", move || {
        let mut last_messages: Option<serde_json::Value> = None;
        let mut last_pending: Vec<Pending> = Vec::new();
        let mut last_error: Option<String> = None;
        let mut failures = 0u32;
        let mut title_checked = false;
        while flag.load(Ordering::Relaxed) {
            let mut busy = false;
            match fetch(&poll_id) {
                Ok((messages, pending)) => {
                    failures = 0;
                    busy = !pending.is_empty() || busy_raw(&messages);
                    let changed =
                        last_messages.as_ref() != Some(&messages) || pending != last_pending;
                    last_error = None;
                    if changed {
                        let finished = messages["data"].as_array().and_then(|a| a.last()).is_some_and(|m| {
                            m["type"].as_str() == Some("assistant") && !m["time"]["completed"].is_null()
                        });
                        if !title_checked && finished {
                            // The server names a session after its first turn: bring the new title
                            // to the header and the list.
                            title_checked = true;
                            if let Ok(rows) = crate::fetch_sessions() {
                                let open = poll_id.clone();
                                handle.update_if(move |s: &mut State, _tx| {
                                    let mut changed = false;
                                    if let Screen::Session { title, .. } = &mut s.screen {
                                        if let Some(info) = rows.iter().find(|r| r.id == open) {
                                            if !info.title.is_empty() && *title != info.title {
                                                *title = info.title.clone();
                                                changed = true;
                                            }
                                        }
                                    }
                                    s.sessions = rows;
                                    changed
                                });
                            }
                        }
                        last_messages = Some(messages.clone());
                        last_pending = pending.clone();
                        let session = poll_id.clone();
                        handle.update_if(move |s: &mut State, _tx| {
                            apply(s, &session, messages, pending);
                            true
                        });
                    }
                }
                Err(e) => {
                    failures += 1;
                    if failures == 3 {
                        // The bundled server may have been reaped; boot it again before giving up.
                        let _ = runtime::ensure_running();
                    }
                    if last_error.as_deref() != Some(e.as_str()) {
                        last_error = Some(e.clone());
                        let session = poll_id.clone();
                        handle.update_if(move |s: &mut State, _tx| {
                            if s.load_errors.get(&session) == Some(&e) {
                                return false;
                            }
                            s.load_errors.insert(session, e);
                            true
                        });
                    }
                }
            }
            std::thread::sleep(if busy { POLL_LIVE } else { POLL_REST });
        }
    });
    if spawned.is_err() {
        s.load_errors
            .insert(id, "Could not start the transcript reader.".into());
    }
}

/// Lands one fetch on the UI thread: merge optimistic prompts, keep the dock's queue in step.
fn apply(s: &mut State, session: &str, raw: serde_json::Value, pending: Vec<Pending>) {
    let fetched = opencode_kit::model::parse_messages(&raw);
    let mut messages = fetched.clone();
    if let Some(locals) = s.local.get_mut(session) {
        locals.retain(|m| {
            let Message::User { id, .. } = m else {
                return false;
            };
            !fetched
                .iter()
                .any(|f| matches!(f, Message::User { id: fid, .. } if fid == id))
        });
        messages.extend(locals.iter().cloned());
    }
    let t = s.transcripts.entry(session.to_owned()).or_default();
    t.session = session.to_owned();
    t.messages = messages;
    s.load_errors.remove(session);
    // A late reply for the session the user just left must not drive the new screen's dock.
    if session_id(s) == Some(session) {
        s.pending = pending;
        session_view::dock::permission::sync(s);
    }
}

/// The session a screen belongs to: the timeline itself or its actions page.
fn current_session(s: &State) -> Option<(String, String)> {
    match &s.screen {
        Screen::Session { id, title } | Screen::Actions { id, title } => Some((id.clone(), title.clone())),
        _ => None,
    }
}

/// Opens the actions page (rename, archive, delete) for the open session.
fn open_actions(s: &mut State) {
    let Some((id, title)) = current_session(s) else {
        return;
    };
    s.delete_confirm = None;
    s.send_error = None;
    s.screen = Screen::Actions { id, title };
}

/// Back from the actions page to the timeline.
fn back_to_session(s: &mut State) {
    let Screen::Actions { id, title } = s.screen.clone() else {
        return;
    };
    s.delete_confirm = None;
    s.send_error = None;
    s.screen = Screen::Session { id, title };
}

/// Opens the rename page for the open session, with its title in the field.
fn start_rename(s: &mut State) {
    let Some((id, title)) = current_session(s) else {
        return;
    };
    s.delete_confirm = None;
    s.send_error = None;
    s.edit = TextEdit::new(title.as_str());
    s.screen = Screen::Rename { id };
}

/// Back from the rename page without saving.
fn cancel_rename(s: &mut State) {
    let Screen::Rename { id } = s.screen.clone() else {
        return;
    };
    let title = s
        .sessions
        .iter()
        .find(|info| info.id == id)
        .map(|info| info.title.clone())
        .unwrap_or_else(|| "Session".to_owned());
    s.send_error = None;
    s.edit = TextEdit::new("");
    s.screen = Screen::Session { id, title };
}

/// Saves the rename page's title (`PATCH /api/session/:id`), then reopens the session.
fn submit_rename(s: &mut State) {
    let Screen::Rename { id } = s.screen.clone() else {
        return;
    };
    let title = s.edit.text.trim().to_owned();
    if title.is_empty() {
        s.send_error = Some("Type a title first.".into());
        return;
    }
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.send_error = None;
    let spawned = rune::task::spawn("android-rename", move || {
        let result = server().and_then(|server| {
            server.rename_session(&id, &title).map_err(|e| e.to_string())
        });
        handle.update_if(move |s: &mut State, _tx| {
            match &result {
                Ok(()) => {
                    if let Some(info) = s.sessions.iter_mut().find(|info| info.id == id) {
                        info.title.clone_from(&title);
                    }
                    if let Screen::Rename { .. } = s.screen {
                        s.screen = Screen::Session { id: id.clone(), title: title.clone() };
                        s.edit = TextEdit::new("");
                    }
                }
                Err(e) => s.send_error = Some(format!("Could not rename the session: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.send_error = Some("Could not start the rename task.".into());
    }
}

/// The rename page: the title in a field, Save and Cancel.
pub(crate) fn rename_page(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let [top, right, bottom, left] = cx.safe_area();
    let mut page = col()
        .key("rename-page")
        .w_full()
        .h_full()
        .pt(12.0 + top)
        .pr(18.0 + right)
        .pb(12.0 + bottom.max(cx.keyboard_inset()))
        .pl(18.0 + left)
        .gap(10.0)
        .fill(t.bg)
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(text("Rename session").font(type_::TITLE).color(t.text).grow(1.0)),
        )
        .child(
            rune::text_input(&s.edit, type_::BODY)
                .key("rename-title")
                .label("Session title")
                .w_full()
                .h(44.0)
                .padding(10.0)
                .radius(10.0)
                .fill(t.card)
                .color(t.text)
                .placeholder("Session title", t.text_secondary)
                .on_edit(|s: &mut State| &mut s.edit)
                .on_submit(|s: &mut State, _tx| submit_rename(s)),
        )
        .child(
            row()
                .gap(10.0)
                .child(button_label("Cancel", dark, cancel_rename))
                .child(button_label("Save", dark, submit_rename)),
        );
    if let Some(err) = &s.send_error {
        page = page.child(text(err.clone()).font(CAPTION).color(t.text_secondary));
    }
    page
}

/// A plain button for the rename page (the list's `button` lives in `lib.rs`).
fn button_label(label: &'static str, dark: bool, on_press: impl Fn(&mut State) + 'static) -> El {
    let t = tok::theme(dark);
    el()
        .role("button")
        .label(label)
        .focusable(true)
        .h(40.0)
        .px(14.0)
        .radius(10.0)
        .fill(t.card)
        .on_press(on_press)
        .child(text(label).font(type_::BODY).color(t.text))
}

/// Desktop's Compact: the server summarizes the session into a fresh context.
fn compact_press(s: &mut State, id: String) {
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.send_error = None;
    let spawned = rune::task::spawn("android-compact", move || {
        let result = server().and_then(|server| {
            server
                .compact(&id, "", None)
                .map_err(|e| e.to_string())
        });
        handle.update_if(move |s: &mut State, _tx| {
            match &result {
                Ok(()) => back_to_session(s),
                Err(e) => s.send_error = Some(format!("Could not compact the session: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.send_error = Some("Could not start the compact task.".into());
    }
}

/// Exports the session as Desktop's Export does (`{ info, messages }`), then asks where to save it.
fn export_press(s: &mut State, id: String) {
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.send_error = None;
    let spawned = rune::task::spawn("android-export", move || {
        let result = server().and_then(|server| server.export_session(&id).map_err(|e| e.to_string()));
        handle.update_if(move |s: &mut State, tx| {
            match result {
                Ok((name, text)) => {
                    let options = rune::FileDialogOptions {
                        file_name: Some(name),
                        ..Default::default()
                    };
                    tx.pick_save_file(options, move |s: &mut State, result, _tx| match result {
                        Ok(Some(file)) => {
                            if let Err(e) = file.write_bytes(text.as_bytes()) {
                                s.send_error = Some(format!("Could not write the export: {e}"));
                            }
                        }
                        Ok(None) => {}
                        Err(e) => s.send_error = Some(format!("Could not open the save dialog: {e}")),
                    });
                }
                Err(e) => s.send_error = Some(format!("Could not export the session: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.send_error = Some("Could not start the export task.".into());
    }
}

/// Archives the session (`PATCH /api/session/:id` archive), then returns to the list.
fn archive_press(s: &mut State, id: String) {
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.send_error = None;
    let spawned = rune::task::spawn("android-archive", move || {
        let result = server().and_then(|server| server.archive(&id).map_err(|e| e.to_string()));
        handle.update_if(move |s: &mut State, _tx| {
            match &result {
                Ok(()) => {
                    s.sessions.retain(|info| info.id != id);
                    s.transcripts.remove(&id);
                    s.local.remove(&id);
                    s.load_errors.remove(&id);
                    close(s);
                }
                Err(e) => s.send_error = Some(format!("Could not archive the session: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.send_error = Some("Could not start the archive task.".into());
    }
}

/// The actions page: rename, archive, delete the open session.
pub(crate) fn actions_page(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let [top, right, bottom, left] = cx.safe_area();
    let (id, title) = match &s.screen {
        Screen::Actions { id, title } => (id.clone(), title.clone()),
        _ => return el(),
    };
    let confirming = s.delete_confirm.as_deref() == Some(id.as_str());
    let mut page = col()
        .key("actions-page")
        .w_full()
        .h_full()
        .pt(12.0 + top)
        .pr(18.0 + right)
        .pb(12.0 + bottom.max(cx.keyboard_inset()))
        .pl(18.0 + left)
        .gap(10.0)
        .fill(t.bg)
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(button_label("‹ Session", dark, back_to_session))
                .child(
                    text(title)
                        .font(type_::BODY)
                        .color(t.text)
                        .truncate()
                        .grow(1.0),
                ),
        )
        .child(
            action_card("Rename", "Change the title", false, |s: &mut State| start_rename(s), dark),
        )
        .child(action_card(
            "Archive",
            "Hide it from the session list",
            false,
            move |s: &mut State| archive_press(s, id.clone()),
            dark,
        ))
        .child(action_card(
            "Compact",
            "Summarize the conversation to free context",
            false,
            move |s: &mut State| compact_press(s, id.clone()),
            dark,
        ))
        .child(action_card(
            "Export",
            "Save this session as JSON",
            false,
            move |s: &mut State| export_press(s, id.clone()),
            dark,
        ))
        .child(action_card(
            if confirming { "Delete?" } else { "Delete" },
            if confirming { "Tap again to delete it for good" } else { "Two taps to delete it for good" },
            true,
            delete_press,
            dark,
        ));
    if let Some(err) = &s.send_error {
        page = page.child(text(err.clone()).font(CAPTION).color(t.text_secondary));
    }
    page
}

/// A full-width actions-page row: a label, a caption under it, and a press handler.
fn action_card(
    label: &str,
    caption: &str,
    danger: bool,
    on_press: impl Fn(&mut State) + 'static,
    dark: bool,
) -> El {
    let t = tok::theme(dark);
    let color = if danger { session_view::palette::pal(dark).danger } else { t.text };
    el()
        .role("button")
        .label(label)
        .focusable(true)
        .w_full()
        .padding(14.0)
        .radius(10.0)
        .fill(t.card)
        .on_press(on_press)
        .child(text(label.to_owned()).font(type_::BODY).color(color))
        .child(text(caption.to_owned()).font(CAPTION).color(t.text_secondary))
}

/// The header's Delete: asks on the first tap, deletes the session on the second.
fn delete_press(s: &mut State) {
    let Some((id, _)) = current_session(s) else {
        return;
    };
    if s.delete_confirm.as_deref() != Some(id.as_str()) {
        s.delete_confirm = Some(id);
        return;
    }
    s.delete_confirm = None;
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.send_error = None;
    let spawned = rune::task::spawn("android-delete", move || {
        let result = server().and_then(|server| {
            server.delete_session(&id).map_err(|e| e.to_string())
        });
        handle.update_if(move |s: &mut State, _tx| {
            match &result {
                Ok(()) => {
                    s.sessions.retain(|info| info.id != id);
                    s.transcripts.remove(&id);
                    s.local.remove(&id);
                    s.load_errors.remove(&id);
                    close(s);
                }
                Err(e) => s.send_error = Some(format!("Could not delete the session: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.send_error = Some("Could not start the delete task.".into());
    }
}

/// Closes the session screen and returns to the list.
pub(crate) fn close(s: &mut State) {
    stop_poll(s);
    s.screen = Screen::List;
    s.pending.clear();
    s.send_error = None;
    crate::refresh_sessions(s);
}

/// Re-reads a session that failed once.
pub(crate) fn retry(s: &mut State, id: String) {
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.load_errors.remove(&id);
    let _ = rune::task::spawn("android-session-retry", move || {
        let result = fetch(&id);
        handle.update_if(move |s: &mut State, _tx| {
            match result {
                Ok((raw, pending)) => apply(s, &id, raw, pending),
                Err(e) => {
                    s.load_errors.insert(id, e);
                }
            }
            true
        });
    });
}

fn session_id(s: &State) -> Option<&str> {
    match &s.screen {
        Screen::Session { id, .. } => Some(id),
        _ => None,
    }
}

fn session_title(s: &State) -> Option<&str> {
    match &s.screen {
        Screen::Session { title, .. } => Some(title),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Sending, stopping, and answering requests

impl State {
    fn send(&mut self, tx: &mut Tx) {
        let Some(session) = session_id(self).map(str::to_owned) else {
            return;
        };
        let text = self.edit.text.trim().to_owned();
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let mid = opencode_kit::client::message_id();
        let pick = self.selection();
        self.edit = TextEdit::new("");
        self.send_error = None;
        // The attachments' bytes ride inline in the prompt request (`FileInput::inline`).
        let files: Vec<opencode_kit::prompt::FileInput> = self
            .attachments
            .iter()
            .map(|a| opencode_kit::prompt::FileInput::inline(&a.name, &a.mime, a.bytes.clone()))
            .collect();
        self.attachments.clear();
        let prompt = opencode_kit::prompt::Prompt {
            id: Some(mid.clone()),
            text: text.clone(),
            files,
            agent: (!pick.agent.is_empty()).then(|| pick.agent.clone()),
            model: (!pick.model.id.is_empty()).then_some(pick.model.clone()),
            ..Default::default()
        };
        self.local
            .entry(session.clone())
            .or_default()
            .push(Message::User {
                id: mid.clone(),
                text,
            });
        if let Some(t) = self.transcripts.get_mut(&session) {
            if let Some(local) = self.local.get(&session).and_then(|l| l.last()) {
                t.messages.push(local.clone());
            }
        }
        session_view::composer::land(self, &session, &mid, "prompt", tx);
        let sent = rune::task::spawn("android-send", move || {
            let result = server().and_then(|server| {
                server
                    .send(&session, &prompt)
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
            if let Err(e) = result {
                handle.update_if(move |s: &mut State, _tx| {
                    s.send_error = Some(format!("Could not send the prompt: {e}"));
                    true
                });
            }
        });
        if sent.is_err() {
            self.send_error = Some("Could not start the send task.".into());
        }
    }

    fn stop_run(&mut self, tx: &mut Tx) {
        let Some(session) = session_id(self).map(str::to_owned) else {
            return;
        };
        let Some(handle) = self.handle.clone() else {
            return;
        };
        tx.instant();
        let _ = rune::task::spawn("android-stop", move || {
            if let Ok(server) = server() {
                let _ = server.stop(&session);
            }
            handle.update_if(|_s: &mut State, _tx| false);
        });
    }

    fn reply_permission(&mut self, request: &str, decision: &str) {
        let Some(pending) = self.pending.iter().find(|p| p.id() == request).cloned() else {
            return;
        };
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let session = pending.session().to_owned();
        self.replying.insert(request.to_owned());
        let id = request.to_owned();
        let decision = decision.to_owned();
        let _ = rune::task::spawn("android-permission", move || {
            let result = server().and_then(|server| {
                server
                    .reply_permission(&session, &id, &decision)
                    .map_err(|e| e.to_string())
            });
            handle.update_if(move |s: &mut State, _tx| {
                s.replying.remove(&id);
                if let Err(e) = &result {
                    s.send_error = Some(format!("Could not answer the request: {e}"));
                } else {
                    s.pending.retain(|p| p.id() != id);
                    s.dock.forget(&id);
                }
                true
            });
        });
    }

    fn submit_form(&mut self, request: &str) {
        let Some(Pending::Form {
            session, fields, ..
        }) = self.pending.iter().find(|p| p.id() == request).cloned()
        else {
            return;
        };
        let Some(answer) = self.dock.answer(request, &fields) else {
            self.send_error = Some("Answer the questions first.".into());
            return;
        };
        let Some(handle) = self.handle.clone() else {
            return;
        };
        self.replying.insert(request.to_owned());
        let id = request.to_owned();
        let _ = rune::task::spawn("android-form", move || {
            let result = server().and_then(|server| {
                server
                    .reply_form(&session, &id, answer)
                    .map_err(|e| e.to_string())
            });
            handle.update_if(move |s: &mut State, _tx| {
                s.replying.remove(&id);
                if let Err(e) = &result {
                    s.send_error = Some(format!("Could not answer the question: {e}"));
                } else {
                    s.pending.retain(|p| p.id() != id);
                    s.dock.forget(&id);
                }
                true
            });
        });
        self.send_error = None;
    }

    fn dismiss_form(&mut self, request: &str) {
        let Some(Pending::Form { session, .. }) = self.pending.iter().find(|p| p.id() == request).cloned()
        else {
            return;
        };
        let Some(handle) = self.handle.clone() else {
            return;
        };
        let id = request.to_owned();
        let _ = rune::task::spawn("android-form-cancel", move || {
            let result = server().and_then(|server| {
                server
                    .cancel_form(&session, &id)
                    .map_err(|e| e.to_string())
            });
            handle.update_if(move |s: &mut State, _tx| {
                s.replying.remove(&id);
                if let Err(e) = &result {
                    s.send_error = Some(format!("Could not dismiss the question: {e}"));
                } else {
                    s.pending.retain(|p| p.id() != id);
                    s.dock.forget(&id);
                }
                true
            });
        });
        self.send_error = None;
    }
}

// ---------------------------------------------------------------------------------------------
// Host implementations

impl TimelineHost for State {
    fn knobs(&self) -> &Knobs {
        &self.knobs
    }
    fn clock(&self) -> f64 {
        self.clock
    }
    fn now_ms(&self) -> i64 {
        self.now_ms
    }
    fn reduced_motion(&self) -> bool {
        true
    }
    fn active_session_id(&self) -> Option<&str> {
        session_id(self)
    }
    fn with_transcript<R>(&self, session: &str, f: impl FnOnce(&Transcript) -> R) -> Option<R> {
        self.transcripts.get(session).map(f)
    }
    fn session_title(&self, session: &str) -> Option<String> {
        session_title(self).map(str::to_owned).or_else(|| {
            self.sessions
                .iter()
                .find(|info| info.id == session)
                .map(|info| info.title.clone())
        })
    }
    fn content_width(&self) -> f32 {
        (self.width - 32.0).clamp(280.0, 696.0)
    }
    fn open_link(&mut self, url: &str, tx: &mut Tx) {
        let _ = tx.open_url(url);
    }
    fn loading_error(&self, session: &str) -> Option<&str> {
        self.load_errors.get(session).map(String::as_str)
    }
    fn retry_loading(&mut self, session: &str, _tx: &mut Tx) {
        retry(self, session.to_owned());
    }
    fn can_switch_model(&self) -> bool {
        true
    }
    fn switch_model(&mut self, tx: &mut Tx) {
        // The free-limit notice's inline action: the same model dialog the toolbar opens.
        self.open_picker(session_view::pickers::Kind::Model);
        tx.instant();
    }
    session_view::delegate_view_state!(view);
}

impl ComposerHost for State {
    fn composer_edit(&self) -> &TextEdit {
        &self.edit
    }
    fn composer_edit_mut(&mut self) -> &mut TextEdit {
        &mut self.edit
    }
    fn composer_send(&mut self, tx: &mut Tx) {
        self.send(tx);
    }
    fn composer_stop(&mut self, tx: &mut Tx) {
        self.stop_run(tx);
    }
    fn composer_face(&self, p: &session_view::palette::Pal) -> Option<Vec<El>> {
        session_view::dock::face(self, p)
    }
    fn composer_face_transition(&self) -> rune::Transition {
        session_view::dock::face_transition(self.knobs())
    }
    fn composer_face_bare(&self) -> bool {
        session_view::dock::bare(self)
    }
    fn composer_placeholder(&self) -> String {
        "Message OpenCode…".to_owned()
    }
    fn composer_attachments(&self) -> &[opencode_kit::model::Attachment] {
        &self.attachments
    }
    fn composer_pick_attachment(&mut self, tx: &mut Tx) {
        // The Android document picker (SAF) behind Rune's `pick_files`.
        tx.pick_files(rune::FileDialogOptions::default(), |s: &mut State, result, _tx| {
            let handles = match result {
                Ok(Some(handles)) => handles,
                Ok(None) => return,
                Err(e) => {
                    s.send_error = Some(format!("Could not open the picker: {e}"));
                    return;
                }
            };
            for handle in handles {
                let name = handle.name().to_owned();
                let mime = handle.mime().map(str::to_owned).unwrap_or_else(|| mime_for(&name));
                match handle.read_bytes() {
                    Ok(bytes) if bytes.len() <= session_view::composer::attachments::MAX_BYTES => {
                        s.attachments.push(opencode_kit::model::Attachment {
                            mime,
                            name,
                            bytes: bytes.into(),
                            media: None,
                        });
                    }
                    Ok(bytes) => s.send_error =
                        Some(format!("{name} is {} MB; the limit is {} MB.", bytes.len() >> 20, session_view::composer::attachments::MAX_BYTES >> 20)),
                    Err(e) => s.send_error = Some(format!("Could not read {name}: {e}")),
                }
            }
        });
    }
    fn composer_paste_attachment(&mut self, attachment: opencode_kit::model::Attachment) -> bool {
        self.attachments.push(attachment);
        true
    }
    fn composer_remove_attachment(&mut self, identity: &str) {
        self.attachments
            .retain(|a| session_view::images::identity(a) != identity);
    }
    fn composer_toolbar_items(&self, p: &session_view::palette::Pal, _scope: &str, _queues: bool) -> Vec<El> {
        // The `+` (system picker) beside the agent and model triggers.
        let mut out = vec![session_view::composer::attach_button::<State>(p)];
        out.extend(session_view::pickers::view::triggers(self, p));
        out
    }
}

impl DockHost for State {
    fn dock(&self) -> &session_view::dock::Dock {
        &self.dock
    }
    fn dock_mut(&mut self) -> &mut session_view::dock::Dock {
        &mut self.dock
    }
    fn dock_pending(&self, id: &str) -> Vec<Pending> {
        self.pending
            .iter()
            .filter(|p| p.session() == id || p.session() == "global")
            .cloned()
            .collect()
    }
    fn dock_parent(&self, _id: &str) -> Option<String> {
        None
    }
    fn dock_session_label(&self, _id: &str) -> Option<String> {
        session_title(self).map(str::to_owned)
    }
    fn dock_reply_permission(&mut self, id: &str, decision: &str) {
        self.reply_permission(id, decision);
    }
    fn dock_submit_form(&mut self, id: &str) {
        self.submit_form(id);
    }
    fn dock_dismiss_form(&mut self, id: &str) {
        self.dismiss_form(id);
    }
    fn dock_waiting(&self, id: &str) -> bool {
        self.pending.iter().any(|p| p.id() == id)
    }
    fn dock_busy(&self, id: &str) -> bool {
        self.replying.contains(id)
    }
    fn dock_refocus(&self) -> bool {
        true
    }
}

impl PickerHost for State {
    fn pickers(&self) -> &session_view::pickers::Pickers {
        &self.pickers
    }
    fn pickers_mut(&mut self) -> &mut session_view::pickers::Pickers {
        &mut self.pickers
    }
    fn picker_scope(&self) -> String {
        session_id(self).unwrap_or("draft").to_owned()
    }
    fn picker_running(&self) -> Option<Selection> {
        let id = session_id(self)?;
        let info = self.sessions.iter().find(|info| info.id == id)?;
        Some(Selection {
            model: info.model.clone(),
            agent: info.agent.clone(),
            effort: Effort::Inherited,
        })
    }
    fn picker_fallback_model(&self) -> Option<opencode_kit::model::ModelRef> {
        self.pickers.fallback_model()
    }
    fn picker_model_actions(&self) -> Vec<ModelAction> {
        // No Manage on the phone: it hides models, and the list is short enough already.
        vec![ModelAction::Connect]
    }
    fn picker_model_action(&mut self, action: ModelAction, _tx: &mut Tx) {
        if action == ModelAction::Connect {
            self.close_picker(false);
            crate::providers::load(self);
        }
    }
    fn picker_open_unpaid(&mut self, _tx: &mut Tx) -> bool {
        self.close_picker(false);
        crate::providers::load(self);
        true
    }
}

/// The app's per-frame poll: advances the shared timeline's animations.
pub(crate) fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    s.clock = now;
    s.now_ms = now_ms();
    let resized = std::mem::take(&mut s.width_dirty);
    // The list shows sessions a desktop session or another device made through this server;
    // re-read it slowly while it is on screen.
    if s.ready && matches!(s.screen, Screen::List) && !s.busy && s.now_ms - s.list_refreshed > 5_000 {
        crate::refresh_sessions(s);
    }
    resized
        | session_view::poll(s, now, tx)
        | session_view::pickers::hover::poll(s, now, tx)
}

/// Android's Back (Rune's `Escape`): dismiss an open picker, else leave the screen.
pub(crate) fn on_key(s: &mut State, ev: &rune::KeyEvent, tx: &mut Tx) -> bool {
    if ev.key != rune::Key::Escape {
        return false;
    }
    if s.pickers.open().is_some() {
        s.close_picker(true);
        return true;
    }
    match s.screen {
        Screen::Connect { .. } | Screen::Providers => {
            crate::providers::close(s);
            true
        }
        Screen::Session { .. } => {
            close(s);
            true
        }
        Screen::Rename { .. } => {
            cancel_rename(s);
            true
        }
        Screen::Actions { .. } => {
            back_to_session(s);
            true
        }
        Screen::List => false,
    }
}

/// Connects the timeline's background wakers (image decoding, display math).
///
/// `setup` runs before the server has booted, so the password is read when an image is fetched,
/// not now.
pub(crate) fn setup(s: &mut State, waker: rune::Waker) {
    s.view.setup(waker, false);
    let fetch: session_view::images::Fetch = Arc::new(|hash| {
        let server = runtime::server().ok_or_else(|| "the bundled server is not running".to_owned())?;
        server.media(hash).map_err(|e| e.to_string())
    });
    s.view.media.set_fetch(fetch);
    // Markdown pictures: a workspace file through the bundled server's `/api/fs/read`, a web
    // picture straight from the web — what Desktop does in `set_media_fetch`.
    let files: session_view::images::markdown::FileFetch = Arc::new(|directory: &str, path: &str| {
        let server = runtime::server().ok_or_else(|| "the bundled server is not running".to_owned())?;
        let encoded = encode_fs_path(path);
        let dir = encode_uri_component(directory);
        server
            .get_bytes(&format!("/api/fs/read/{encoded}?location%5Bdirectory%5D={dir}"))
            .map_err(|e| e.to_string())
    });
    s.view
        .media
        .markdown
        .set_fetch(files, Arc::new(opencode_platform::web_fetch::get));
}

/// `encodeURIComponent`: everything but the unreserved characters is percent-encoded.
fn encode_uri_component(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A file path as the server's `/api/fs/read/:path` wants it: segments joined by `/`.
fn encode_fs_path(path: &str) -> String {
    path.split('/')
        .filter(|seg| !seg.is_empty())
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

/// The MIME type for a picked file the platform did not label, by extension.
fn mime_for(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
    .to_owned()
}

// ---------------------------------------------------------------------------------------------
// The screen

fn header(s: &State, p: &session_view::palette::Pal, title: &str) -> El {
    let mut bar = row()
        .key("session-header")
        .w_full()
        .h(52.0)
        .px(10.0)
        .gap(10.0)
        .center_y()
        .fill(p.bg_base)
        .child(
            el()
                .role("button")
                .label("Sessions")
                .focusable(true)
                .h(36.0)
                .px(10.0)
                .radius(8.0)
                .fill(p.layer1)
                .on_press(|s: &mut State| close(s))
                .child(text("‹ Sessions").font(type_::BODY).color(p.text)),
        )
        .child(
            text(title.to_owned())
                .font(type_::BODY)
                .color(p.text)
                .truncate()
                .grow(1.0),
        );
    bar = bar.child(
        el()
            .role("button")
            .label("Session actions")
            .focusable(true)
            .size(36.0, 36.0)
            .radius(8.0)
            .fill(p.layer1)
            .center()
            .on_press(|s: &mut State| open_actions(s))
            .child(text("⋯").font(type_::BODY).color(p.text)),
    );
    if let Some(err) = &s.send_error {
        bar = bar.child(text(err.clone()).font(CAPTION).color(p.danger).truncate());
    }
    bar
}

pub(crate) fn page(s: &State, cx: &mut Cx<State>) -> El {
    let (id, title) = match &s.screen {
        Screen::Session { id, title } => (id.as_str(), title.as_str()),
        _ => return el(),
    };
    let dark = cx.system_dark();
    let t = tok::theme(dark);
    let p = session_view::palette::pal(dark);
    session_view::themes::set_active("");
    // A phone is narrower than every breakpoint the shared UI has; drawers already do this.
    session_view::style::set_narrow(true);
    session_view::scroller::set_device_scale(cx.env().scale);
    session_view::style::set_content_w(s.content_width());
    let [top, right, bottom, left] = cx.safe_area();
    let bottom_pad = bottom.max(cx.keyboard_inset());

    let body = match s.transcripts.get(id) {
        Some(t) => session_view::read_only(s, p, id, Some(t)),
        None => session_view::read_only(s, p, id, None),
    };

    let mut page = col()
        .key("session-page")
        .w_full()
        .h_full()
        .pt(top)
        .pr(right)
        .pb(bottom_pad + 6.0)
        .pl(left)
        .fill(p.bg_base)
        .on_layout_tx(|s: &mut State, r: [f32; 4], tx: &mut Tx| {
            if r[2] > 0.0 && (s.width - r[2]).abs() > 0.5 {
                s.width = r[2];
                s.width_dirty = true;
                tx.request_poll();
            }
        });
    page = page.child(header(s, p, title)).child(
        col()
            .key("conversation")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(body),
    );

    if s.load_errors.contains_key(id) && !s.transcripts.contains_key(id) {
        page = page.child(
            text("Reading the transcript…")
                .font(CAPTION)
                .color(t.text_secondary),
        );
    }

    page = page.child(session_view::composer::dock(s, p));

    let mut overlays = session_view::overlays(s, p, cx);
    overlays.extend(session_view::pickers::view::layer(s, p));
    let mut root = el().w_full().h_full().fill(t.bg).child(page);
    root = root.children(overlays);
    root
}
