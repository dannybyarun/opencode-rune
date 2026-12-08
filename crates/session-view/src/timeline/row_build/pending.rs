//! Memoized and unmemoized row builders for delivered user prompts (`RowContent::User`) and
//! undelivered steers (`RowContent::Pending`, `RowContent::PendingFooter`).

use opencode_kit::model::{self, Message, Transcript};
use rune::{El, col};

use super::RowShell;
use super::super::group_hash::RowMemoContext;
use super::super::{Place, RowSpec, parts, turn_of, user_bubble};
use crate::TimelineHost;
use crate::palette::Pal;

#[derive(Clone, Copy)]
pub(super) struct PromptLayout {
    pub(super) above: bool,
    pub(super) below: bool,
    pub(super) top: f32,
}

impl RowSpec {
    pub(super) fn memo_user_row<S: TimelineHost>(
        &self,
        s: &S,
        p: &Pal,
        t: &Transcript,
        cx: &RowMemoContext<'_>,
        shell: Option<RowShell<'_>>,
        (message, layout): (usize, PromptLayout),
    ) -> Option<El> {
        let PromptLayout { above, below, top } = layout;
        let Message::User { id, text, .. } = &t.messages[message] else {
            return None;
        };
        if s.user_glow_at(id).is_some()
            || s.user_menu_open_on(id)
            || !model::user_comments(id).is_empty()
            || !opencode_kit::mention::user_mentions(id).is_empty()
        {
            return None;
        }
        let display = parts::user_display_body(id, text);
        let body = display.as_ref();
        if body.contains("ses_") {
            return None;
        }
        let expanded = s.expanded();
        let prompt_state = expanded.get_prefixed(crate::fold::KEY_PREFIX, id);
        let prompt_present = prompt_state.is_some();
        let open = prompt_state == Some(crate::disclosure::Disclosure::Open);
        let shutting = matches!(prompt_state, Some(crate::disclosure::Disclosure::Shutting { .. }));
        let fold_user = s.fold_user_messages();
        let past = fold_user && open && crate::fold::is_past(&t.session, id);
        let viewport = if fold_user && crate::fold::needs_viewport(body) {
            crate::fold::viewport_for(s, &t.session, body)
        } else {
            crate::fold::default_viewport()
        };
        let resolved_fold = crate::fold::Fold { viewport, past };
        let quotes = expanded.stamp_parts("quote-open:", id, ":");
        let fold_spring = (prompt_present || quotes != 0).then(|| {
            let sp = crate::disclosure::fold(s.knobs());
            [sp.duration.to_bits(), sp.bounce.to_bits()]
        });
        let (turn, more) = if s.assistive() {
            (turn_of(t, message), s.more_above(&t.session))
        } else {
            ((0, 0), false)
        };
        let ver = (
            cx.base,
            id.as_str(),
            body,
            [above, below, past, fold_user, prompt_present, open, shutting, s.smooth_timeline(), s.assistive()],
            (quotes, fold_spring),
            [viewport.to_bits(), top.to_bits()],
            s.user_status_version(id),
            (turn, more),
        );
        Some(self.memo_row(p, shell, ver, || {
            let run = Place { above, below, top, fold: resolved_fold };
            self.wrap_turn(s, turn, more, body, user_bubble(s, p, &t.session, id, body, run, 0.0, false, None))
        }))
    }

    pub(super) fn memo_pending_row<S: TimelineHost>(
        &self,
        s: &S,
        p: &Pal,
        t: &Transcript,
        cx: &RowMemoContext<'_>,
        shell: Option<RowShell<'_>>,
        (id, layout): (&str, PromptLayout),
    ) -> Option<El> {
        let PromptLayout { above, below, top } = layout;
        let item = s.inbox_for(&t.session).and_then(|i| i.items.iter().find(|i| i.id == id))?;
        if s.user_menu_open_on(id)
            || !model::user_comments(id).is_empty()
            || !opencode_kit::mention::user_mentions(id).is_empty()
        {
            return None;
        }
        let label = s.pending_steer_label(item);
        if label.contains("ses_") {
            return None;
        }
        let expanded = s.expanded();
        let prompt_state = expanded.get_prefixed(crate::fold::KEY_PREFIX, id);
        let prompt_present = prompt_state.is_some();
        let open = prompt_state == Some(crate::disclosure::Disclosure::Open);
        let shutting = matches!(prompt_state, Some(crate::disclosure::Disclosure::Shutting { .. }));
        let fold_user = s.fold_user_messages();
        let past = fold_user && open && crate::fold::is_past(&t.session, id);
        let viewport = if fold_user && crate::fold::needs_viewport(&label) {
            crate::fold::viewport_for(s, &t.session, &label)
        } else {
            crate::fold::default_viewport()
        };
        let resolved_fold = crate::fold::Fold { viewport, past };
        let quotes = expanded.stamp_parts("quote-open:", id, ":");
        let fold_spring = (prompt_present || quotes != 0).then(|| {
            let sp = crate::disclosure::fold(s.knobs());
            [sp.duration.to_bits(), sp.bounce.to_bits()]
        });
        let ver = (
            cx.base,
            id,
            label.as_str(),
            [above, below, past, fold_user, prompt_present, open, shutting, s.smooth_timeline()],
            (quotes, fold_spring),
            [viewport.to_bits(), top.to_bits()],
            s.user_status_version(id),
        );
        Some(self.memo_row(p, shell, ver, || {
            let run = Place { above, below, top, fold: resolved_fold };
            self.wrap(s, user_bubble(s, p, &t.session, id, &label, run, 0.0, true, None))
        }))
    }

    pub(super) fn memo_pending_footer_row<S: TimelineHost>(
        &self,
        s: &S,
        p: &Pal,
        cx: &RowMemoContext<'_>,
        shell: Option<RowShell<'_>>,
    ) -> El {
        let ver = (cx.base, s.reduced_motion());
        self.memo_row(p, shell, ver, || self.wrap(s, parts::pending_footer_row(s, p)))
    }

    pub(super) fn build_user_unmemoized<S: TimelineHost>(
        &self,
        s: &S,
        p: &Pal,
        t: &Transcript,
        message: usize,
        layout: PromptLayout,
    ) -> El {
        let PromptLayout { above, below, top } = layout;
        let Message::User { id, text, .. } = &t.messages[message] else {
            unreachable!()
        };
        let display = parts::user_display_body(id, text);
        let body = display.as_ref();
        let glow = s.user_glow_at(id).map_or(0.0, |at| crate::knobs::glow(s.knobs(), s.clock() - at));
        let fold_user = s.fold_user_messages();
        let past = fold_user
            && s.expanded().contains(&crate::fold::key(id))
            && crate::fold::is_past(&t.session, id);
        let needs_vp = !model::user_comments(id).is_empty()
            || (fold_user
                && (crate::fold::needs_viewport(body)
                    || !opencode_kit::mention::user_mentions(id).is_empty()
                    || body.contains("ses_")));
        let viewport = if needs_vp { crate::fold::viewport(s, &t.session) } else { crate::fold::default_viewport() };
        let run = Place { above, below, top, fold: crate::fold::Fold { viewport, past } };
        let bubble = user_bubble(
            s,
            p,
            &t.session,
            id,
            body,
            run,
            glow,
            false,
            crate::user_parts::quotes_on_message(s, p, id, text, false),
        );
        if !s.assistive() {
            return self.wrap(s, bubble);
        }
        self.wrap_turn(s, turn_of(t, message), s.more_above(&t.session), body, bubble)
    }

    pub(super) fn build_pending_unmemoized<S: TimelineHost>(
        &self,
        s: &S,
        p: &Pal,
        t: &Transcript,
        id: &str,
        layout: PromptLayout,
    ) -> El {
        let PromptLayout { above, below, top } = layout;
        let item = s.inbox_for(&t.session).and_then(|i| i.items.iter().find(|i| i.id == id));
        let el = match item {
            Some(item) => {
                let comment_vp = (!model::user_comments(id).is_empty()).then(|| crate::fold::viewport(s, &t.session));
                let cards = crate::user_parts::quotes_on_message(s, p, id, &item.text, true);
                let label = if cards.is_some() { item.text.clone() } else { s.pending_steer_label(item) };
                let fold_user = s.fold_user_messages();
                let past = fold_user
                    && s.expanded().contains(&crate::fold::key(id))
                    && crate::fold::is_past(&t.session, id);
                let viewport = comment_vp.unwrap_or_else(|| {
                    let needs_vp = fold_user
                        && (crate::fold::needs_viewport(&label)
                            || !opencode_kit::mention::user_mentions(id).is_empty()
                            || label.contains("ses_"));
                    if needs_vp { crate::fold::viewport(s, &t.session) } else { crate::fold::default_viewport() }
                });
                let run = Place { above, below, top, fold: crate::fold::Fold { viewport, past } };
                user_bubble(s, p, &t.session, id, &label, run, 0.0, true, cards)
            }
            None => col(),
        };
        self.wrap(s, el)
    }
}
