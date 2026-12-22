//! Which agents wait for the user, and telling the user about it.

use konsol_core::{TaskStatus, Tone};

use crate::app::App;
use crate::desktop_notify::{self, Delivery};

/// Ordered by urgency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AttentionKind {
    /// Finished its turn or its work.
    Done,
    Failed,
    /// Cannot go on without an answer.
    Asks,
}

impl AttentionKind {
    pub fn tone(self) -> Tone {
        match self {
            Self::Done => Tone::Success,
            Self::Failed => Tone::Danger,
            Self::Asks => Tone::Warning,
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Done => "is ready",
            Self::Failed => "failed",
            Self::Asks => "needs you",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Attention {
    pub kind: AttentionKind,
    /// The user has looked at the tab since.
    pub seen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Alert {
    pub title: String,
    pub body: String,
}

impl App {
    fn tab_in_view(&self, tab_id: &str) -> bool {
        self.window_focused
            && self.active_orchestration.is_none()
            && self.active_project.is_none()
            && self.tabs.get(self.active).is_some_and(|t| t.id == tab_id)
    }

    /// The agent in `tab_id` came to need the user. Repeated reports of the
    /// same need do not notify again.
    pub(crate) fn raise_attention(&mut self, tab_id: &str, kind: AttentionKind, text: &str) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            return;
        };
        let title = tab.title.clone();
        let seen = self.tab_in_view(tab_id);
        if let Some(old) = self.attention.get(tab_id)
            && !old.seen
            && old.kind >= kind
        {
            return;
        }
        self.busy_tabs.remove(tab_id);
        if seen && kind != AttentionKind::Asks {
            self.attention.remove(tab_id);
            return;
        }
        self.attention
            .insert(tab_id.to_string(), Attention { kind, seen });
        self.background_dirty = true;
        if !seen {
            let first_line = text.lines().map(str::trim).find(|l| !l.is_empty());
            self.alerts.push(Alert {
                title: format!("{title} {}", kind.verb()),
                body: first_line.unwrap_or("").to_string(),
            });
        }
    }

    /// The agent works again, so it needs nobody.
    pub(crate) fn clear_attention(&mut self, tab_id: &str) {
        if self.attention.remove(tab_id).is_some() {
            self.background_dirty = true;
        }
    }

    pub(crate) fn turn_running(&mut self, idx: usize) {
        let id = self.tasks[idx].id.clone();
        self.seen_status.insert(id, TaskStatus::Working);
        if let Some(tab) = self.tasks[idx].tab_id.clone() {
            self.clear_attention(&tab);
        }
    }

    /// Regular part: notice status changes of tasks, mark what is in view as
    /// seen and send collected notifications as one.
    pub(crate) fn attention_tick(&mut self) {
        for i in 0..self.tasks.len() {
            let task = &self.tasks[i];
            let status = task.status;
            let before = self
                .seen_status
                .get(&task.id)
                .copied()
                .unwrap_or(TaskStatus::Starting);
            if before == status {
                continue;
            }
            let Some(tab_id) = task.tab_id.clone() else {
                continue;
            };
            if task.verifying {
                continue;
            }
            self.seen_status.insert(task.id.clone(), status);
            let note = task.note.clone().unwrap_or_default();
            let kind = match status {
                TaskStatus::Failed => AttentionKind::Failed,
                TaskStatus::Done => AttentionKind::Done,
                TaskStatus::Waiting if self.asks_user(i) => AttentionKind::Asks,
                // A silent shell command is just busy.
                TaskStatus::Waiting if task.command.is_none() => AttentionKind::Done,
                _ => continue,
            };
            // The lead agent hears about its helpers and reports itself.
            if kind != AttentionKind::Asks && self.has_live_parent(i) {
                continue;
            }
            self.raise_attention(&tab_id, kind, &note);
        }
        let known: std::collections::HashSet<&str> =
            self.tasks.iter().map(|t| t.id.as_str()).collect();
        self.seen_status.retain(|id, _| known.contains(id.as_str()));

        let visible = self
            .tabs
            .get(self.active)
            .map(|t| t.id.clone())
            .filter(|id| self.tab_in_view(id));
        if let Some(id) = visible
            && let Some(state) = self.attention.get_mut(&id)
            && !state.seen
        {
            state.seen = true;
            if state.kind != AttentionKind::Asks {
                self.attention.remove(&id);
            }
            self.background_dirty = true;
        }
        self.send_alerts();
    }

    fn asks_user(&self, idx: usize) -> bool {
        let task = &self.tasks[idx];
        task.note.as_deref().is_some_and(|n| {
            n.starts_with("awaiting ") || n.starts_with("prompt timed out waiting")
        }) || self
            .permissions
            .iter()
            .any(|p| p.status.is_pending() && Some(&p.tab_id) == task.tab_id.as_ref())
    }

    fn has_live_parent(&self, idx: usize) -> bool {
        self.tasks[idx].parent_id.as_deref().is_some_and(|parent| {
            self.tasks
                .iter()
                .any(|t| (t.id == parent || t.title == parent) && t.tab_id.is_some())
        })
    }

    fn send_alerts(&mut self) {
        let alerts = std::mem::take(&mut self.alerts);
        if alerts.is_empty() || !self.cfg.features.notifications {
            return;
        }
        if self.window_focused {
            // The mark on the tab and this line are enough.
            let last = &alerts[alerts.len() - 1];
            let text = format!("{} · Ctrl+B w", last.title);
            self.toast(text, Tone::Info);
            self.background_dirty = true;
            return;
        }
        let (title, body) = match &alerts[..] {
            [one] => (one.title.clone(), one.body.clone()),
            many => (
                format!("{} agents need you", many.len()),
                many.iter()
                    .map(|a| a.title.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        };
        if let Delivery::Terminal(bytes) = desktop_notify::send(&title, &body)
            && !cfg!(test)
        {
            use std::io::Write;
            // Same thread as drawing, so it never lands inside a frame.
            let mut out = std::io::stdout();
            let _ = out.write_all(bytes.as_bytes()).and_then(|()| out.flush());
        }
        self.sent_alerts.push(Alert { title, body });
        let excess = self.sent_alerts.len().saturating_sub(20);
        self.sent_alerts.drain(..excess);
    }

    /// Tab of the agent that should be looked at next: unseen before seen,
    /// questions before results, then tab order after the active one.
    pub(crate) fn next_waiting_tab(&self) -> Option<usize> {
        let n = self.tabs.len();
        let in_view = self.tabs.get(self.active).map(|t| t.id.as_str());
        (1..=n)
            .map(|step| (self.active + step) % n)
            .filter_map(|i| {
                let id = self.tabs[i].id.as_str();
                let state = self.attention.get(id)?;
                (in_view != Some(id) || !self.tab_in_view(id))
                    .then_some((i, (state.seen, std::cmp::Reverse(state.kind))))
            })
            .min_by_key(|(_, rank)| *rank)
            .map(|(i, _)| i)
    }

    pub(crate) fn jump_to_waiting(&mut self) {
        match self.next_waiting_tab() {
            Some(idx) => {
                self.select_tab(idx);
                self.focus = konsol_core::Focus::Center;
            }
            None => self.toast("No agent is waiting for you", Tone::Info),
        }
    }

    /// Whether any agent or task command works right now.
    pub(crate) fn agents_working(&self) -> bool {
        let alive = |id: &str| {
            self.tabs
                .iter()
                .any(|t| t.id == id && t.terminal.is_alive())
        };
        self.tasks.iter().any(|t| {
            matches!(t.status, TaskStatus::Working | TaskStatus::Starting)
                && t.tab_id.as_deref().is_some_and(alive)
        }) || self.busy_tabs.iter().any(|id| alive(id))
            || self
                .tabs
                .iter()
                .any(|t| t.terminal.is_acp() && t.terminal.is_busy() && !self.asks_in_tab(&t.id))
    }

    fn asks_in_tab(&self, tab_id: &str) -> bool {
        self.permissions
            .iter()
            .any(|p| p.status.is_pending() && p.tab_id == tab_id)
    }
}
