use std::{
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_channel::Sender;
use rune::TextEdit;

use super::history::History;
use crate::tarragon::{
    Destination, Navigation, SearchChange, SearchInput, TarragonAction, TarragonCommand,
    TarragonEvent, TarragonSelection, TarragonSnapshot,
};

/// A field holding `text`, with the caret at its end.
fn field(text: &str) -> TextEdit {
    let mut edit = TextEdit::new(text.replace(['\r', '\n', '\t'], " "));
    edit.set_caret(edit.text.len());
    edit.focused = true;
    edit
}

#[derive(Default)]
pub(super) struct Page {
    /// The query: the committed text of the surface's field, which itself belongs to Rune.
    pub text: String,
    /// The field with its caret and undo history, while a child page uses the surface's.
    parked: TextEdit,
    pub snapshot: Option<Rc<TarragonSnapshot>>,
    pub selected: usize,
    pub title: Option<String>,
    pub placeholder: Option<String>,
    destination: Option<Destination>,
    submission: Option<u64>,
    pub(super) message: Option<String>,
    saved_selection: Option<(String, String)>,
}

impl Page {
    fn accept(&mut self, snapshot: TarragonSnapshot) {
        self.message = None;
        self.selected = self.selected.min(snapshot.list.len().saturating_sub(1));
        self.snapshot = Some(Rc::new(snapshot));
    }

    pub fn current(&self) -> Option<&TarragonSnapshot> {
        self.snapshot
            .as_deref()
            .filter(|s| self.submission == Some(s.submission) && s.input == self.text)
    }

    fn forget(&mut self, sender: &Sender<TarragonCommand>) {
        if let Some(id) = self.submission.take() {
            let _ = sender.try_send(TarragonCommand::Search(SearchChange::Forget(id)));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    None,
    Redraw,
    Text,
    Query,
    Close,
}

struct Activation {
    owner: u64,
    keep_open: bool,
}

/// Owners of actions still running anywhere; a reopened launcher has a fresh session.
static IN_FLIGHT: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn in_flight() -> std::sync::MutexGuard<'static, Vec<u64>> {
    IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Feed every worker event here, including while no launcher is open.
pub(in crate::rune_shell) fn action_settled(event: &TarragonEvent) {
    match event {
        TarragonEvent::Selection { owner, .. } => in_flight().retain(|o| o != owner),
        TarragonEvent::Connection {
            connected: false, ..
        } => in_flight().clear(),
        _ => {}
    }
}

pub(super) struct Session {
    pub page: Page,
    sender: Sender<TarragonCommand>,
    action_gate: Option<std::sync::Arc<crate::tarragon::ActionGate>>,
    parents: Vec<Page>,
    pending: Option<Activation>,
    offline: Option<String>,
    pub history: History,
    pub generation: u64,
    last_dispatch: Option<Instant>,
    finished: bool,
}

impl Session {
    pub fn new(sender: Sender<TarragonCommand>, history: History) -> Self {
        Self {
            sender,
            action_gate: None,
            page: Page::default(),
            parents: Vec::new(),
            pending: None,
            offline: None,
            history,
            generation: 0,
            last_dispatch: None,
            finished: false,
        }
    }

    pub(super) fn with_action_gate(
        mut self,
        gate: std::sync::Arc<crate::tarragon::ActionGate>,
    ) -> Self {
        self.action_gate = Some(gate);
        self
    }

    fn send_action(&self, command: TarragonCommand) -> bool {
        let command = match &self.action_gate {
            Some(gate) => gate.scope(command),
            None => command,
        };
        self.sender.try_send(command).is_ok()
    }

    pub fn connected(&self) -> bool {
        self.offline.is_none()
    }

    pub fn needs_query(&self) -> bool {
        self.connected() && (self.page.destination.is_some() || !self.page.text.trim().is_empty())
    }

    pub fn dispatch_delay(&self) -> Duration {
        self.last_dispatch.map_or(Duration::ZERO, |last| {
            Duration::from_millis(16).saturating_sub(last.elapsed())
        })
    }

    pub fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.page.forget(&self.sender);
        self.pending = None;
        if self.needs_query() {
            self.page.message = Some("SEARCHING".into());
        } else {
            self.page.snapshot = None;
            self.page.selected = 0;
            self.page.message = None;
        }
    }

    pub fn dispatch(&mut self, permit: crate::tarragon::ActionPermit) {
        if !self.needs_query() {
            return;
        }
        self.last_dispatch = Some(Instant::now());
        let mut input = SearchInput::new(self.page.text.clone());
        input.destination = self.page.destination.clone();
        input.permit = Some(permit);
        let id = input.id;
        crate::latency::mark_dispatch();
        if self
            .sender
            .try_send(TarragonCommand::Search(SearchChange::Submit(input)))
            .is_ok()
        {
            self.page.submission = Some(id);
        } else {
            self.page.message = Some("Search worker unavailable".into());
        }
    }

    pub fn status(&self) -> String {
        if let Some(message) = self.offline.as_ref().or(self.page.message.as_ref()) {
            return message.clone();
        }
        if let Some(snapshot) = &self.page.snapshot {
            let count = snapshot.list.len();
            let total = snapshot.plugins.len();
            let pending = snapshot
                .plugins
                .values()
                .filter(|p| p.state == "pending")
                .count();
            let errors = snapshot
                .plugins
                .values()
                .filter(|p| p.state == "error")
                .count();
            let complete = total - pending;
            if count == 0 && pending == 0 {
                return format!("NO RESULTS  //  {complete} PLUGINS COMPLETE");
            }
            let mut status = format!("{count} RESULTS  //  {complete}/{total} PLUGINS");
            if pending > 0 {
                status.push_str(&format!("  //  {pending} PENDING"))
            }
            if errors > 0 {
                status.push_str(&format!("  //  {errors} ERRORS"))
            }
            let elapsed = snapshot
                .plugins
                .values()
                .map(|p| p.elapsed_ms)
                .fold(0., f64::max);
            if pending == 0 && elapsed > 0. {
                status.push_str(&format!("  //  {elapsed:.1} MS"))
            }
            return status;
        }
        if self.page.submission.is_some() {
            "Searching…".into()
        } else if self.pending.is_none() && !in_flight().is_empty() {
            "ACTION STILL PENDING".into()
        } else {
            "READY  //  TYPE TO SEARCH".into()
        }
    }

    pub fn has_parent(&self) -> bool {
        !self.parents.is_empty()
    }

    pub fn depth(&self) -> usize {
        self.parents.len()
    }

    /// Show `text` in the field as the current page's query.
    fn replace(&mut self, edit: &mut TextEdit, text: &str) {
        *edit = field(text);
        self.page.text.clone_from(&edit.text);
    }

    pub fn back(&mut self, edit: &mut TextEdit) -> Change {
        let Some(mut parent) = self.parents.pop() else {
            return Change::None;
        };
        self.page.forget(&self.sender);
        self.generation = self.generation.wrapping_add(1);
        if let Some((plugin, id)) = parent.saved_selection.take() {
            parent.selected = parent
                .current()
                .and_then(|s| s.list.iter().position(|r| r.plugin == plugin && r.id == id))
                .unwrap_or(0);
        }
        *edit = std::mem::take(&mut parent.parked);
        edit.focused = true;
        self.page = parent;
        self.history.reset();
        self.pending = None;
        Change::Text
    }

    fn open_destination(
        &mut self,
        destination: Destination,
        title: Option<String>,
        placeholder: Option<String>,
        edit: &mut TextEdit,
    ) -> Change {
        if destination.plugin.is_empty()
            || destination
                .context
                .as_ref()
                .is_some_and(|context| context.len() > 4096 || context.contains('\0'))
        {
            self.page.message = Some("Invalid TarraGon destination".into());
            return Change::Redraw;
        }
        let text = destination.text.clone();
        let page = Page {
            destination: Some(destination),
            title,
            placeholder,
            ..Page::default()
        };
        self.page.message = None;
        self.page.saved_selection = self
            .page
            .current()
            .and_then(|s| s.list.get(self.page.selected))
            .map(|r| (r.plugin.clone(), r.id.clone()));
        self.history.reset();
        self.page.parked = std::mem::take(edit);
        self.parents.push(std::mem::replace(&mut self.page, page));
        self.replace(edit, &text);
        Change::Query
    }

    pub fn activate(&mut self, edit: &mut TextEdit) -> Change {
        let Some(row) = self
            .page
            .current()
            .and_then(|s| s.list.get(self.page.selected))
        else {
            return Change::None;
        };
        let Some(action) = row.default_action() else {
            self.page.message = Some(
                if row.actions.is_empty() {
                    "RESULT HAS NO ACTION"
                } else {
                    "SHIFT+ENTER FOR ACTIONS"
                }
                .into(),
            );
            return Change::Redraw;
        };
        self.execute(self.page.selected, &action.clone(), edit)
    }

    pub fn record_query(&mut self) {
        self.history.record(&self.page.text);
    }

    pub fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            self.record_query();
            for page in std::iter::once(&mut self.page).chain(&mut self.parents) {
                page.forget(&self.sender);
            }
        }
    }

    pub fn reload(&mut self) -> Change {
        self.page.message = Some(
            if self.send_action(TarragonCommand::Reload) {
                "RELOADING TARRAGON"
            } else {
                "Search worker unavailable"
            }
            .into(),
        );
        Change::Redraw
    }

    pub fn execute(
        &mut self,
        index: usize,
        action: &TarragonAction,
        edit: &mut TextEdit,
    ) -> Change {
        if self.offline.is_some() {
            return Change::None;
        }
        let Some(snapshot) = self.page.current() else {
            return Change::None;
        };
        let Some(row) = snapshot
            .list
            .get(index)
            .filter(|row| row.actions.contains(action))
        else {
            return Change::None;
        };
        match action.action_type.as_deref() {
            Some("query_replace") => {
                if let Some(query) = &action.query {
                    self.record_query();
                    self.replace(edit, query);
                    self.page.destination = None;
                    return Change::Query;
                }
                self.page.message = Some("QUERY REPLACE HAS NO QUERY".into());
            }
            Some("open") => {
                if let Some(mut destination) = action.destination.clone() {
                    destination.issuer = row.plugin.clone();
                    return self.open_destination(
                        destination,
                        action.title.clone(),
                        action.placeholder.clone(),
                        edit,
                    );
                }
                self.page.message = Some("Action has no destination".into());
            }
            _ => {
                if self.pending.is_some() {
                    return Change::None;
                }
                static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
                let owner = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
                let context = self
                    .page
                    .destination
                    .as_ref()
                    .filter(|d| d.plugin == row.plugin)
                    .and_then(|d| d.context.clone());
                let selection = TarragonSelection {
                    owner,
                    query_id: snapshot.query_id.clone(),
                    plugin: row.plugin.clone(),
                    result_id: row.id.clone(),
                    action: action.name.clone(),
                    offer_id: action.offer_id.clone(),
                    no_frecency: action.no_frecency,
                    context,
                };
                if self.send_action(TarragonCommand::Select(selection)) {
                    self.record_query();
                    in_flight().push(owner);
                    self.pending = Some(Activation {
                        owner,
                        keep_open: action.action_type.as_deref() == Some("keep_open"),
                    });
                    self.page.message = Some("RUNNING ACTION".into());
                } else {
                    self.page.message = Some("Search worker unavailable".into());
                }
            }
        }
        Change::Redraw
    }

    fn page_for(&mut self, submission: u64) -> Option<&mut Page> {
        std::iter::once(&mut self.page)
            .chain(&mut self.parents)
            .find(|p| p.submission == Some(submission))
    }

    pub fn event(&mut self, event: TarragonEvent, edit: &mut TextEdit) -> Change {
        match event {
            TarragonEvent::Connection { connected, message } => {
                self.offline = if connected {
                    None
                } else {
                    for page in std::iter::once(&mut self.page).chain(&mut self.parents) {
                        page.snapshot = None;
                        // The worker deliberately does not replay a cross-plugin destination.
                        if page
                            .destination
                            .as_ref()
                            .is_some_and(|d| d.issuer != d.plugin)
                        {
                            page.submission = None;
                            page.message = Some("Edit the query to reconnect this plugin".into());
                        }
                    }
                    self.pending = None;
                    Some(message.unwrap_or_else(|| "TARRAGON OFFLINE".into()))
                };
            }
            TarragonEvent::Results(snapshot) => {
                let active = self.page.submission == Some(snapshot.submission);
                let Some(page) = self.page_for(snapshot.submission) else {
                    return Change::None;
                };
                if page.text != snapshot.input {
                    return Change::None;
                }
                if active {
                    crate::latency::mark_results();
                }
                page.accept(snapshot);
                if !active {
                    return Change::None;
                }
            }
            TarragonEvent::QueryError {
                submission,
                message,
            } => {
                let active = self.page.submission == Some(submission);
                let Some(page) = self.page_for(submission) else {
                    return Change::None;
                };
                page.snapshot = None;
                page.message = Some(message);
                if !active {
                    return Change::None;
                }
            }
            TarragonEvent::Progress { owner, message } => {
                if self.pending.as_ref().is_none_or(|p| p.owner != owner) {
                    return Change::None;
                }
                self.page.message = Some(message);
            }
            TarragonEvent::Selection {
                owner,
                success,
                message,
                next,
            } => {
                let Some(pending) = self.pending.take_if(|p| p.owner == owner) else {
                    return Change::None;
                };
                if success {
                    match next {
                        Some(Navigation::Open {
                            issuer,
                            mut destination,
                            title,
                            placeholder,
                        }) => {
                            destination.issuer = issuer;
                            return self.open_destination(destination, title, placeholder, edit);
                        }
                        Some(Navigation::Back) if self.has_parent() => return self.back(edit),
                        None if !pending.keep_open => return Change::Close,
                        _ => {}
                    }
                }
                self.page.message = Some(message);
            }
            TarragonEvent::Error(message) => self.page.message = Some(message),
            TarragonEvent::Reload { success, message } => {
                self.page.message = Some(if success {
                    "TARRAGON RELOADED".into()
                } else {
                    message
                });
            }
            TarragonEvent::Status(_) => return Change::None,
        }
        Change::Redraw
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_action_settling_keeps_the_others_pending() {
        let settle = |owner| TarragonEvent::Selection {
            owner,
            success: true,
            message: String::new(),
            next: None,
        };
        in_flight().extend([u64::MAX - 1, u64::MAX]);
        action_settled(&settle(u64::MAX));
        assert!(in_flight().contains(&(u64::MAX - 1)));
        action_settled(&settle(u64::MAX - 1));
        assert!(!in_flight().contains(&(u64::MAX - 1)));
    }
}
