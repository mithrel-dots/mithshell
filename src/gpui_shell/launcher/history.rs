use gpui::{App, DisplayId, Global};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

type Entries = Rc<RefCell<Vec<String>>>;
#[derive(Default)]
struct OutputHistory(HashMap<DisplayId, Entries>);
impl Global for OutputHistory {}

#[derive(Default)]
pub(super) struct History {
    entries: Entries,
    cursor: Option<usize>,
    draft: String,
}

impl History {
    pub fn for_output(display: Option<DisplayId>, cx: &mut App) -> Self {
        let Some(display) = display else {
            return Self::default();
        };
        if !cx.has_global::<OutputHistory>() {
            cx.set_global(OutputHistory::default());
            cx.observe_displays(|_, cx| {
                let displays = cx.displays();
                cx.global_mut::<OutputHistory>()
                    .0
                    .retain(|id, _| displays.iter().any(|d| d.id() == *id));
            })
            .detach();
        }
        let entries = cx
            .global_mut::<OutputHistory>()
            .0
            .entry(display)
            .or_default()
            .clone();
        Self {
            entries,
            ..Self::default()
        }
    }

    pub fn reset(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    pub fn record(&mut self, query: &str) {
        self.reset();
        if query.trim().is_empty() {
            return;
        }
        let mut entries = self.entries.borrow_mut();
        entries.retain(|s| s != query);
        entries.push(query.to_owned());
        if entries.len() > 100 {
            entries.remove(0);
        }
    }

    pub fn recall(&mut self, older: bool, current: &str) -> Option<String> {
        let entries = self.entries.borrow();
        let index = if older {
            let previous = self.cursor.unwrap_or(entries.len()).checked_sub(1)?;
            if self.cursor.is_none() {
                self.draft = current.to_owned();
            }
            previous
        } else {
            let next = self.cursor? + 1;
            if next >= entries.len() {
                self.cursor = None;
                return Some(std::mem::take(&mut self.draft));
            }
            next
        };
        self.cursor = Some(index);
        entries.get(index).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recall_survives_reopen_but_stays_private_to_the_output() {
        let mut first = History::default();
        let mut other = History::default();
        first.record("  ");
        for id in 0..101 {
            first.record(&id.to_string());
        }
        first.record(" 51 ");
        first.record("99");
        let mut again = History {
            entries: first.entries.clone(),
            ..History::default()
        };
        assert_eq!(again.entries.borrow().len(), 100);
        assert_eq!(again.recall(true, "draft").as_deref(), Some("99"));
        assert_eq!(again.recall(true, "").as_deref(), Some(" 51 "));
        assert_eq!(again.recall(false, "").as_deref(), Some("99"));
        assert_eq!(again.recall(false, "").as_deref(), Some("draft"));
        assert!(again.recall(false, "").is_none());
        assert!(other.recall(true, "").is_none());
    }
}
