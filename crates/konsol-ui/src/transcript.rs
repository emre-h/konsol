//! ACP session transcript with cached line layout.
//!
//! Wrapping a long session on every frame is far too slow, so the height of
//! each entry is remembered and only visible entries keep their wrapped text.
//! Entries can only be changed through methods that drop the affected cache.

use std::cell::RefCell;
use std::ops::Deref;
use std::sync::Arc;

use konsol_core::TranscriptEntry;

use crate::text::wrap_plain;

#[derive(Debug, Clone, Default)]
struct Slot {
    /// Number of wrapped body lines; `None` when it must be computed.
    body_len: Option<usize>,
    body: Option<Arc<Vec<String>>>,
}

#[derive(Debug, Clone, Default)]
struct Layout {
    width: usize,
    slots: Vec<Slot>,
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    entries: Vec<TranscriptEntry>,
    layout: RefCell<Layout>,
}

/// One visible row of a transcript.
pub(crate) enum Row<'a> {
    Header(&'a TranscriptEntry),
    /// Line `.2` of the wrapped text `.1`.
    Body(&'a TranscriptEntry, Arc<Vec<String>>, usize),
    Blank,
}

impl Deref for Transcript {
    type Target = [TranscriptEntry];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl From<Vec<TranscriptEntry>> for Transcript {
    fn from(entries: Vec<TranscriptEntry>) -> Self {
        Self {
            entries,
            layout: RefCell::default(),
        }
    }
}

fn wrap_body(entry: &TranscriptEntry, width: usize) -> Vec<String> {
    if entry.text.trim().is_empty() {
        Vec::new()
    } else {
        wrap_plain(&entry.text, width)
    }
}

impl Transcript {
    pub fn push(&mut self, entry: TranscriptEntry) {
        self.entries.push(entry);
    }

    pub fn last_mut(&mut self) -> Option<&mut TranscriptEntry> {
        let last = self.entries.len().checked_sub(1)?;
        self.entry_mut(last)
    }

    /// The newest entry matching `pred`.
    pub fn find_last_mut(
        &mut self,
        pred: impl Fn(&TranscriptEntry) -> bool,
    ) -> Option<&mut TranscriptEntry> {
        let index = self.entries.iter().rposition(pred)?;
        self.entry_mut(index)
    }

    fn entry_mut(&mut self, index: usize) -> Option<&mut TranscriptEntry> {
        if let Some(slot) = self.layout.get_mut().slots.get_mut(index) {
            *slot = Slot::default();
        }
        self.entries.get_mut(index)
    }

    pub fn drop_oldest(&mut self, count: usize) {
        let count = count.min(self.entries.len());
        self.entries.drain(..count);
        let slots = &mut self.layout.get_mut().slots;
        slots.drain(..count.min(slots.len()));
    }

    /// Total rows when wrapped to `width` columns. Every entry has a header and
    /// a blank row around its body.
    pub(crate) fn height(&self, width: usize) -> usize {
        let mut layout = self.layout.borrow_mut();
        if layout.width != width {
            layout.width = width;
            layout.slots.clear();
        }
        layout.slots.resize(self.entries.len(), Slot::default());
        let mut total = 0;
        for (entry, slot) in self.entries.iter().zip(&mut layout.slots) {
            let body_len = match slot.body_len {
                Some(len) => len,
                None => {
                    let len = wrap_body(entry, width).len();
                    slot.body_len = Some(len);
                    len
                }
            };
            total += body_len + 2;
        }
        total
    }

    /// Rows `skip..skip + take` of the transcript wrapped to `width` columns.
    pub(crate) fn rows(&self, width: usize, skip: usize, take: usize) -> Vec<Row<'_>> {
        self.height(width);
        let mut layout = self.layout.borrow_mut();
        let end = skip.saturating_add(take);
        let mut rows = Vec::new();
        let mut first = 0;
        for (entry, slot) in self.entries.iter().zip(&mut layout.slots) {
            let body_len = slot.body_len.unwrap_or(0);
            let next = first + body_len + 2;
            if next <= skip || first >= end {
                slot.body = None;
                first = next;
                continue;
            }
            let body = slot
                .body
                .get_or_insert_with(|| Arc::new(wrap_body(entry, width)));
            for row in skip.max(first)..end.min(next) {
                rows.push(match row - first {
                    0 => Row::Header(entry),
                    n if n <= body_len => Row::Body(entry, body.clone(), n - 1),
                    _ => Row::Blank,
                });
            }
            first = next;
        }
        rows
    }
}
