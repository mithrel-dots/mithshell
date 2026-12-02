use std::{cell::OnceCell, ops::Range, rc::Rc};

use gpui::{
    A11ySubtreeBuilder, A11yTextEdit, Context, Div, EntityInputHandler, Stateful, Window,
    accesskit::{Action, ActionData, Node, NodeId, Role, TextPosition, TextSelection},
    prelude::*,
};
use unicode_segmentation::UnicodeSegmentation;

use super::{SearchView, word_cluster};

// AT-SPI can select individual Unicode scalars, including inside an IME preedit.
// The keyboard editor still moves by grapheme; its source of truth is byte offsets.
struct Run {
    id: NodeId,
    bytes: Range<usize>,
}

fn byte_offset(text: &str, runs: &[Run], position: TextPosition) -> Option<usize> {
    let run = runs.iter().find(|run| run.id == position.node)?;
    text[run.bytes.clone()]
        .char_indices()
        .map(|(i, _)| run.bytes.start + i)
        .chain([run.bytes.end])
        .nth(position.character_index)
}

fn editable_range(text: &str, range: &Range<i32>) -> Option<Range<usize>> {
    let at = |offset| {
        text.char_indices()
            .map(|(i, _)| i)
            .chain([text.len()])
            .nth(usize::try_from(offset).ok()?)
    };
    let start = at(range.start)?;
    let end = if range.end == -1 {
        text.len()
    } else {
        at(range.end)?
    };
    (start <= end).then_some(start..end)
}

fn publish(tree: &mut A11ySubtreeBuilder, text: &str, anchor: usize, head: usize) -> Vec<Run> {
    // AccessKit word starts are u8 indices local to a run. Link long runs on the same line.
    let mut starts = text.char_indices().map(|(i, _)| i).step_by(256);
    let mut from = starts.next().unwrap_or(0);
    let mut in_word = false;
    let mut words = text
        .grapheme_indices(true)
        .filter_map(|(i, cluster)| {
            let word = word_cluster(cluster);
            let start = word && !in_word;
            in_word = word;
            start.then_some(i)
        })
        .peekable();
    let mut runs = Vec::<Run>::new();
    loop {
        let id = tree.synthetic_node_id(runs.len());
        let end = starts.next();
        let bytes = from..end.unwrap_or(text.len());
        let slice = &text[bytes.clone()];
        let mut run = Node::new(Role::TextRun);
        run.set_value(slice);
        run.set_character_lengths(
            slice
                .chars()
                .map(|c| c.len_utf8() as u8)
                .collect::<Vec<_>>(),
        );
        let mut word_starts = Vec::new();
        for (index, (offset, _)) in slice.char_indices().enumerate() {
            if words.next_if_eq(&(from + offset)).is_some() {
                word_starts.push(index as u8);
            }
        }
        run.set_word_starts(word_starts);
        if let Some(previous) = runs.last() {
            run.set_previous_on_line(previous.id);
        }
        if end.is_some() {
            run.set_next_on_line(tree.synthetic_node_id(runs.len() + 1));
        }
        tree.push_child(id, run);
        runs.push(Run { id, bytes });
        let Some(next) = end else { break };
        from = next;
    }
    let position = |byte| {
        let index = runs.partition_point(|run| run.bytes.start <= byte) - 1;
        let run = &runs[index];
        TextPosition {
            node: run.id,
            character_index: text[run.bytes.start..byte].chars().count(),
        }
    };
    tree.parent_node().set_text_selection(TextSelection {
        anchor: position(anchor),
        focus: position(head),
    });
    runs
}

impl SearchView {
    pub(super) fn edit_accessible_text(
        &mut self,
        edit: &A11yTextEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let entry = &self.session.page.entry;
        if crate::gpui_shell::actions_blocked(cx)
            || self.window != Some(window.window_handle())
            || !self.session.connected()
            || entry.marked.is_some()
        {
            return false;
        }
        let range = match edit {
            A11yTextEdit::Replace(range, _)
            | A11yTextEdit::Copy(range)
            | A11yTextEdit::Cut(range) => range.clone(),
            A11yTextEdit::Paste(offset) => *offset..*offset,
        };
        let Some(bytes) = editable_range(&entry.text, &range) else {
            return false;
        };
        match edit {
            A11yTextEdit::Replace(_, text) => {
                self.replace_text_in_range(Some(entry.utf16_range(bytes)), text, window, cx);
            }
            A11yTextEdit::Copy(_) | A11yTextEdit::Cut(_) => {
                if bytes.is_empty() {
                    return true;
                }
                if !window.a11y_write_clipboard(entry.text[bytes.clone()].to_owned()) {
                    return false;
                }
                if matches!(edit, A11yTextEdit::Cut(_)) {
                    self.replace_text_in_range(Some(entry.utf16_range(bytes)), "", window, cx);
                }
            }
            A11yTextEdit::Paste(_) => {
                let Some(text) = window
                    .a11y_read_clipboard()
                    .filter(|text| !text.contains('\0'))
                else {
                    return false;
                };
                self.replace_text_in_range(Some(entry.utf16_range(bytes)), &text, window, cx);
            }
        }
        true
    }

    pub(super) fn accessible_text(
        &self,
        field: Stateful<Div>,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let entry = &self.session.page.entry;
        let text = Rc::<str>::from(entry.text.as_str());
        let (anchor, head) = (entry.anchor, entry.head);
        let runs = Rc::new(OnceCell::new());
        let connected = self.session.connected();
        let field = field.a11y_synthetic_children({
            let text = text.clone();
            let runs = runs.clone();
            move |tree| {
                let _ = runs.set(publish(tree, &text, anchor, head));
                if !connected {
                    tree.parent_node().set_disabled();
                    tree.parent_node().set_read_only();
                }
            }
        });
        if !connected {
            return field;
        }
        let select = cx.listener(move |view, selection: &TextSelection, window, cx| {
            if view.window != Some(window.window_handle())
                || !view.session.connected()
                || view.session.page.entry.text != *text
            {
                return;
            }
            if let Some(runs) = runs.get()
                && let Some(anchor) = byte_offset(&text, runs, selection.anchor)
                && let Some(head) = byte_offset(&text, runs, selection.focus)
            {
                let entry = &mut view.session.page.entry;
                entry.anchor = anchor;
                entry.head = head;
                view.selection_changed(window, cx);
            }
        });
        let field = field.on_a11y_action(Action::SetTextSelection, move |data, window, cx| {
            if let Some(ActionData::SetTextSelection(selection)) = data {
                select(selection, window, cx);
            }
        });
        let edit = cx.listener(|view, text: &str, window, cx| {
            if view.window == Some(window.window_handle()) {
                let end = view.session.page.entry.text.encode_utf16().count();
                view.replace_text_in_range(Some(0..end), text, window, cx);
            }
        });
        field.on_a11y_action(Action::SetValue, move |data, window, cx| {
            if let Some(ActionData::Value(text)) = data {
                edit(text, window, cx);
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::reversed_empty_ranges)] // deliberately reversed ranges are the invalid inputs
    fn editable_ranges_use_scalar_offsets_and_reject_invalid_bounds() {
        let text = "A🙂e\u{301}Z";
        assert_eq!(&text[editable_range(text, &(1..4)).unwrap()], "🙂e\u{301}");
        assert_eq!(&text[editable_range(text, &(3..4)).unwrap()], "\u{301}");
        assert_eq!(editable_range(text, &(5..5)), Some(text.len()..text.len()));
        assert_eq!(
            editable_range(text, &(4..-1)),
            Some(text.len() - 1..text.len())
        );
        for invalid in [-1..1, 3..2, 0..6, 0..-2, 6..6] {
            assert_eq!(editable_range(text, &invalid), None);
        }
    }

    #[test]
    fn selection_positions_are_scoped_to_the_run_and_never_split_a_scalar() {
        let text = "aé🙂e\u{301}";
        let runs = [
            Run {
                id: NodeId(3),
                bytes: 0..3,
            },
            Run {
                id: NodeId(4),
                bytes: 3..text.len(),
            },
        ];
        let byte = |id, index| {
            byte_offset(
                text,
                &runs,
                TextPosition {
                    node: NodeId(id),
                    character_index: index,
                },
            )
        };
        assert_eq!(
            (byte(3, 2), byte(4, 0), byte(4, 1)),
            (Some(3), Some(3), Some(7))
        );
        assert_eq!(
            (byte(4, 3), byte(4, 4), byte(9, 0)),
            (Some(text.len()), None, None)
        );
    }
}
