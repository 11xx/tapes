use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{is_zero, ExchangeMessage, ExchangeView};

/// Explicit truncation reasons for the exchange view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExchangeTruncation {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub window_omitted: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub turn_chars_truncated: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_by_byte_budget: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delegates_omitted_by_byte_budget: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub delegates_omitted_by_limit: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff_omitted_by_byte_budget: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub max_bytes_capped: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub max_bytes_exceeded: bool,
}

impl ExchangeTruncation {
    pub fn is_empty(&self) -> bool {
        self.window_omitted == 0
            && self.turn_chars_truncated == 0
            && self.omitted_by_byte_budget == 0
            && self.delegates_omitted_by_byte_budget == 0
            && self.delegates_omitted_by_limit == 0
            && !self.handoff_omitted_by_byte_budget
            && !self.max_bytes_capped
            && !self.max_bytes_exceeded
    }
}

pub(super) fn enforce_byte_budget(
    view: &mut ExchangeView,
    max_bytes: usize,
    forward_window: bool,
) -> Result<()> {
    finalize_truncation(view);
    if serde_json::to_vec(view)?.len() <= max_bytes {
        return Ok(());
    }

    // If delegates are present and pushing us over max_bytes, hold them aside
    // while sizing the exchange window, then binary-search the leading
    // highest-priority prefix (active first, newest first) that fits the
    // remaining budget in O(log N) serializations. When any active delegate is
    // present, reserve a bounded floor so verbose exchanges cannot starve
    // active running delegates down to zero.
    let held_delegates = view
        .delegates
        .as_mut()
        .filter(|list| !list.is_empty())
        .map(std::mem::take);
    let has_active_delegates = held_delegates.as_ref().is_some_and(|list| {
        list.iter()
            .any(|delegate| matches!(delegate.status.as_str(), "running" | "queued" | "pending"))
    });
    let exchange_budget = if has_active_delegates {
        let floor = (max_bytes / 4).min(16 * 1024);
        max_bytes.saturating_sub(floor)
    } else {
        max_bytes
    };

    // Reserve the operator exchange before any optional handoff metadata.
    if view.provider_handoff.is_some() && serde_json::to_vec(view)?.len() > exchange_budget {
        view.provider_handoff = None;
        view.truncation.handoff_omitted_by_byte_budget = true;
        view.truncation.max_bytes_capped = true;
    }

    // 1. Shrink message texts progressively while serialized JSON exceeds exchange_budget.
    loop {
        finalize_truncation(view);
        let size = serde_json::to_vec(view)?.len();
        if size <= exchange_budget {
            break;
        }
        let max_len = view
            .exchanges
            .iter()
            .flat_map(|pair| {
                std::iter::once(&pair.prompt)
                    .chain(&pair.assistant)
                    .chain(&pair.later_assistant)
            })
            .map(|m| m.text.chars().count())
            .max()
            .unwrap_or(0);
        if max_len == 0 {
            break;
        }
        let next_cap = if max_len <= 16 { 0 } else { max_len / 2 };
        view.truncation.max_bytes_capped = true;
        for pair in &mut view.exchanges {
            cap_message_text(&mut pair.prompt, next_cap);
            for assistant in pair.assistant.iter_mut().chain(&mut pair.later_assistant) {
                cap_message_text(assistant, next_cap);
            }
        }
    }

    // 2. If still over exchange_budget with zero-length message texts, drop excess pairs.
    while !view.exchanges.is_empty() {
        finalize_truncation(view);
        let size = serde_json::to_vec(view)?.len();
        if size <= exchange_budget {
            break;
        }
        view.truncation.max_bytes_capped = true;
        view.truncation.omitted_by_byte_budget += 1;
        if forward_window {
            view.exchanges.pop();
            view.window.omitted_after += 1;
        } else {
            view.exchanges.remove(0);
            view.window.omitted_before += 1;
        }
        view.window.prompts_returned = view.exchanges.len();
    }

    // 3. Fit as many leading (active-first, newest-first) delegates as possible within max_bytes.
    if let Some(all_delegates) = held_delegates {
        let pre_omitted = view.truncation.delegates_omitted_by_byte_budget;
        let total = all_delegates.len();
        let mut lo = 0usize;
        let mut hi = total;
        let mut best = 0usize;
        let prev_capped = view.truncation.max_bytes_capped;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let omitted = pre_omitted + (total - mid);
            view.delegates = Some(all_delegates[..mid].to_vec());
            view.truncation.delegates_omitted_by_byte_budget = omitted;
            view.truncation.max_bytes_capped = prev_capped || omitted > 0;
            finalize_truncation(view);
            if serde_json::to_vec(view)?.len() <= max_bytes {
                best = mid;
                lo = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }
        let omitted = pre_omitted + (total - best);
        view.delegates = Some(all_delegates[..best].to_vec());
        view.truncation.delegates_omitted_by_byte_budget = omitted;
        view.truncation.max_bytes_capped = prev_capped || omitted > 0;
    }

    // 4. Final check: if even the envelope exceeds max_bytes, mark explicitly.
    finalize_truncation(view);
    if serde_json::to_vec(view)?.len() > max_bytes {
        view.truncation.max_bytes_exceeded = true;
        view.truncated = true;
    }
    Ok(())
}

fn cap_message_text(msg: &mut ExchangeMessage, limit: usize) {
    let current = msg.text.chars().count();
    if current <= limit {
        return;
    }
    let original = msg.text_chars.unwrap_or(current);
    msg.text = msg.text.chars().take(limit).collect();
    msg.text_truncated = Some(true);
    msg.text_chars = Some(original);
}

pub(super) fn finalize_truncation(view: &mut ExchangeView) {
    view.truncation.window_omitted = view.window.omitted_before + view.window.omitted_after;
    let mut cut_messages = 0usize;
    for pair in &view.exchanges {
        if pair.prompt.text_truncated == Some(true) {
            cut_messages += 1;
        }
        cut_messages += pair
            .assistant
            .iter()
            .chain(&pair.later_assistant)
            .filter(|a| a.text_truncated == Some(true))
            .count();
    }
    view.truncation.turn_chars_truncated = cut_messages;
    view.truncated = !view.truncation.is_empty();
}
