//! Provider connections: the phone's version of Desktop's Connect dialog. Lists the server's
//! integrations (`GET /api/integration`) and saves an API key with
//! `POST /api/integration/:id/connect/key`; the agent/model pickers read the new provider on the
//! next catalog load.

use std::sync::Arc;

use rune::tok::type_;
use rune::{Cx, El, TextEdit, col, el, row, text};

use crate::runtime;
use crate::{Screen, State};

const CAPTION: rune::TextStyle = rune::TextStyle::new(12.0, 440.0).lh(16.0);

#[derive(Clone, Debug, Default)]
pub(crate) struct ProviderRow {
    pub id: String,
    pub name: String,
    pub connected: bool,
    /// Whether the integration takes an API key (its `key` method).
    pub key: bool,
    /// Whether it only takes an OAuth sign-in, which the phone can only start in a browser.
    pub oauth: bool,
}

fn location_query() -> String {
    format!(
        "location%5Bdirectory%5D={}",
        runtime::WORKSPACE.replace('/', "%2F")
    )
}

pub(crate) fn load(s: &mut State) {
    let Some(handle) = s.handle.clone() else {
        return;
    };
    if s.busy {
        return;
    }
    s.busy = true;
    s.error = None;
    let spawned = rune::task::spawn("android-providers", move || {
        let result = runtime::server()
            .ok_or_else(|| "the bundled server has no password yet".to_owned())
            .and_then(|server| {
                server
                    .get(&format!("/api/integration?{}", location_query()))
                    .map_err(|e| e.to_string())
            })
            .map(|body| parse(&body));
        handle.update_if(move |s: &mut State, _tx| {
            s.busy = false;
            match result {
                Ok(rows) => {
                    s.providers = rows;
                    s.screen = Screen::Providers;
                    s.error = None;
                }
                Err(e) => s.error = Some(format!("Could not list providers: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.busy = false;
        s.error = Some("Could not start the provider task.".into());
    }
}

fn parse(body: &serde_json::Value) -> Vec<ProviderRow> {
    let mut rows: Vec<ProviderRow> = body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item["id"].as_str()?.to_owned();
            let name = item["name"].as_str().unwrap_or(&id).to_owned();
            let methods: Vec<&serde_json::Value> = item["methods"]
                .as_array()
                .map(|list| list.iter().collect())
                .unwrap_or_default();
            let key = methods
                .iter()
                .any(|m| matches!(m["type"].as_str(), Some("key" | "env")));
            let oauth = methods.iter().any(|m| m["type"].as_str() == Some("oauth"));
            let connected = item["connections"]
                .as_array()
                .is_some_and(|c| !c.is_empty());
            Some(ProviderRow {
                id,
                name,
                connected,
                key,
                oauth,
            })
        })
        .collect();
    // Connected first, then the ones that can be connected from the phone, then the rest.
    rows.sort_by_key(|r| (!r.connected, !r.key, r.name.to_lowercase()));
    rows
}

pub(crate) fn open_key(s: &mut State, id: String, name: String) {
    s.edit = TextEdit::new("");
    s.send_error = None;
    s.screen = Screen::Connect { id, name };
}

/// Closes the provider screens and returns to the session list.
pub(crate) fn close(s: &mut State) {
    s.screen = Screen::List;
    s.error = None;
    crate::refresh_sessions(s);
}

pub(crate) fn submit(s: &mut State) {
    let Screen::Connect { id, name } = s.screen.clone() else {
        return;
    };
    let key = s.edit.text.trim().to_owned();
    if key.is_empty() {
        s.send_error = Some("Paste the API key first.".into());
        return;
    }
    let Some(handle) = s.handle.clone() else {
        return;
    };
    s.send_error = None;
    s.busy = true;
    let spawned = rune::task::spawn("android-connect", move || {
        let result = runtime::server()
            .ok_or_else(|| "the bundled server has no password yet".to_owned())
            .and_then(|server| {
                server
                    .write(
                        "POST",
                        &format!("/api/integration/{id}/connect/key"),
                        Some(serde_json::json!({ "key": key })),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
        handle.update_if(move |s: &mut State, _tx| {
            s.busy = false;
            match result {
                Ok(()) => {
                    s.send_error = None;
                    s.status = format!("Connected {name}");
                    crate::session::load_catalog(s);
                    load(s);
                }
                Err(e) => s.send_error = Some(format!("Could not connect {name}: {e}")),
            }
            true
        });
    });
    if spawned.is_err() {
        s.busy = false;
        s.send_error = Some("Could not start the connect task.".into());
    }
}

pub(crate) fn page(s: &State, cx: &mut Cx<State>) -> El {
    let dark = cx.system_dark();
    let t = rune::tok::theme(dark);
    let [top, right, bottom, left] = cx.safe_area();
    let mut page = col()
        .key("providers-page")
        .w_full()
        .h_full()
        .pt(12.0 + top)
        .pr(18.0 + right)
        .pb(12.0 + bottom.max(cx.keyboard_inset()))
        .pl(18.0 + left)
        .gap(10.0)
        .fill(t.bg);

    match &s.screen {
        Screen::Connect { name, .. } => {
            page = page
                .child(
                    row()
                        .gap(10.0)
                        .center_y()
                        .child(nav_button("‹ Providers", dark, |s: &mut State| load(s)))
                        .child(
                            text(format!("Connect {name}"))
                                .font(type_::BODY)
                                .color(t.text)
                                .truncate()
                                .grow(1.0),
                        ),
                )
                .child(
                    text("Paste the provider's API key. It is stored by the bundled server on this phone.")
                        .font(type_::BODY)
                        .color(t.text_secondary),
                )
                .child(
                    rune::text_input(&s.edit, type_::BODY)
                        .key("provider-key")
                        .label("API key")
                        .w_full()
                        .h(44.0)
                        .padding(10.0)
                        .radius(10.0)
                        .fill(t.card)
                        .color(t.text)
                        .placeholder("API key", t.text_secondary)
                        .on_edit(|s: &mut State| &mut s.edit),
                )
                .child(nav_button(
                    if s.busy { "Connecting…" } else { "Connect" },
                    dark,
                    submit,
                ));
            if let Some(err) = &s.send_error {
                page = page.child(text(err.clone()).font(CAPTION).color(t.text_secondary));
            }
            return page;
        }
        Screen::List | Screen::Session { .. } | Screen::Rename { .. } | Screen::Actions { .. } => return el(),
        Screen::Providers => {}
    }

    page = page
        .child(
            row()
                .gap(10.0)
                .center_y()
                .child(nav_button("‹ Sessions", dark, close))
                .child(text("Providers").font(type_::TITLE).color(t.text).grow(1.0)),
        )
        .child(
            text("Connect a provider so the agent can run on your own account.")
                .font(type_::BODY)
                .color(t.text_secondary),
        );

    if s.busy && s.providers.is_empty() {
        page = page.child(text("Loading…").font(type_::BODY).color(t.text_secondary));
    } else if let Some(err) = &s.error {
        page = page.child(text(err.clone()).font(type_::BODY).color(t.text));
    } else if s.providers.is_empty() {
        page = page.child(
            text("No integrations offered by this server.")
                .font(type_::BODY)
                .color(t.text_secondary),
        );
    }

    let scroll = rune::col()
        .key("provider-rows")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(8.0)
        .scroll(rune::ScrollSpec { stick_bottom: false });
    let mut rows = scroll;
    for p in s.providers.clone() {
        let detail = if p.connected {
            "Connected".to_owned()
        } else if p.key {
            "Tap to add an API key".to_owned()
        } else if p.oauth {
            "Sign in from a browser on the desktop app".to_owned()
        } else {
            "Not available on this phone".to_owned()
        };
        let id = p.id.clone();
        let name = p.name.clone();
        let mut card = el()
            .w_full()
            .padding(12.0)
            .radius(10.0)
            .fill(t.card)
            .child(
                text(p.name.clone())
                    .font(type_::BODY)
                    .color(t.text)
                    .truncate(),
            )
            .child(text(detail).font(CAPTION).color(t.text_secondary));
        if p.key && !p.connected {
            card = card.on_press(move |s: &mut State| open_key(s, id.clone(), name.clone()));
        }
        rows = rows.child(card);
    }
    page = page.child(rows);
    if let Some(err) = &s.send_error {
        page = page.child(text(err.clone()).font(CAPTION).color(t.text_secondary));
    }
    page
}

fn nav_button(
    label: &'static str,
    dark: bool,
    on_press: impl Fn(&mut State) + 'static,
) -> El {
    let t = rune::tok::theme(dark);
    el()
        .role("button")
        .label(label)
        .focusable(true)
        .h(36.0)
        .px(10.0)
        .radius(8.0)
        .fill(t.card)
        .on_press(on_press)
        .child(text(label).font(type_::BODY).color(t.text))
}
