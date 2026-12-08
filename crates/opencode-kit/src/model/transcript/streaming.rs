//! Tracks live SSE-opened streaming parts (`opencode#68097`) and active-run assistant steps so
//! paged or restored transcripts without `NoticeKind::Idle` never mistake finished historical
//! steps for an active multi-step turn (`packages/session-ui/src/timeline/turn-phase-machine.ts:15,57`).

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock, PoisonError};

use super::super::{Message, Part};

/// Text and reasoning parts whose `session.{text,reasoning}.started` this client saw
/// (`packages/client/src/solid/data.ts:616-624`, `opencode#68097`).
fn streaming_parts() -> &'static Mutex<HashSet<(String, bool, usize)>> {
    static PARTS: OnceLock<Mutex<HashSet<(String, bool, usize)>>> = OnceLock::new();
    PARTS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Assistant step IDs whose `session.step.started` arrived during an execution that has not yet
/// ended or yielded to a new prompt, keeping multi-step turns live across inter-step gaps.
fn live_run_steps() -> &'static Mutex<HashSet<String>> {
    static STEPS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    STEPS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether assistant message `id` started during an open live SSE execution on this client.
pub fn is_live_run_step(id: &str) -> bool {
    let set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    !set.is_empty() && set.contains(id)
}

pub(super) fn mark_live_run_step(id: &str) {
    if id.is_empty() {
        return;
    }
    let mut set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    if set.len() >= 4096 {
        set.clear();
    }
    set.insert(id.to_owned());
}

pub(super) fn unmark_live_run_step(id: &str) {
    let mut set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    if !set.is_empty() {
        set.remove(id);
    }
}

pub(super) fn clear_live_run_transcript(messages: &[Message]) {
    let mut set = live_run_steps().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|mid| !messages.iter().rev().any(|m| matches!(m, Message::Assistant(a) if a.id == *mid)));
    if set.is_empty() && set.capacity() > 64 {
        set.shrink_to_fit();
    }
}

pub(super) fn stream_ordinal(parts: &[Part], is_text: bool, ordinal: Option<usize>) -> usize {
    ordinal.unwrap_or_else(|| {
        let kind = |p: &Part| if is_text { matches!(p, Part::Text { .. }) } else { matches!(p, Part::Reasoning { .. }) };
        parts.iter().filter(|p| kind(p)).count().saturating_sub(1)
    })
}

pub(super) fn mark_streaming(mid: &str, is_text: bool, ordinal: usize) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.len() >= 4096 {
        set.clear();
    }
    set.insert((mid.to_owned(), is_text, ordinal));
}

pub(super) fn is_streaming(mid: &str, is_text: bool, ordinal: usize) -> bool {
    let set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    !set.is_empty() && set.iter().any(|(m, t, o)| *t == is_text && *o == ordinal && m == mid)
}

pub(super) fn unmark_streaming(mid: &str, is_text: bool, ordinal: usize) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if !set.is_empty() {
        set.retain(|(m, t, o)| !(*t == is_text && *o == ordinal && m == mid));
    }
}

pub(super) fn clear_streaming_message(id: &str) {
    retain_streaming_parts(id, &[]);
}

pub(super) fn retain_streaming_parts(id: &str, keep: &[(bool, usize)]) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|(mid, is_text, ord)| mid != id || keep.contains(&(*is_text, *ord)));
}

pub(super) fn clear_streaming_messages(ids: &HashSet<String>) {
    if ids.is_empty() {
        return;
    }
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|(mid, _, _)| !ids.contains(mid));
}

pub(super) fn clear_streaming_transcript(messages: &[Message]) {
    let mut set = streaming_parts().lock().unwrap_or_else(PoisonError::into_inner);
    if set.is_empty() {
        return;
    }
    set.retain(|(mid, _, _)| !messages.iter().rev().any(|m| matches!(m, Message::Assistant(a) if a.id == *mid)));
    if set.is_empty() && set.capacity() > 64 {
        set.shrink_to_fit();
    }
}
