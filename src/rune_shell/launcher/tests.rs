use rune::{Key, KeyEvent, Mods, TextEdit};

use super::session::{Change, Session};
use crate::tarragon::{
    Navigation, SearchChange, TarragonAction, TarragonCommand, TarragonEvent, TarragonSnapshot,
};

fn submit(
    session: &mut Session,
    commands: &async_channel::Receiver<TarragonCommand>,
    text: &str,
) -> u64 {
    session.page.text = text.into();
    session.invalidate();
    session.dispatch(crate::tarragon::ActionGate::default_for_test());
    let TarragonCommand::Search(SearchChange::Submit(input)) = commands.try_recv().unwrap() else {
        panic!("expected new query")
    };
    assert_eq!(input.text, text);
    input.id
}

fn results(id: u64) -> TarragonEvent {
    let mut snapshot: TarragonSnapshot = serde_json::from_value(serde_json::json!({
        "query_id": "q", "input": "same",
        "list": [{"id": "item", "plugin": "test", "actions": [
            {"name": "secondary", "default": true, "secondary": true},
            {"name": "run", "offer_id": "opaque", "no_frecency": true}
        ]}]
    }))
    .unwrap();
    snapshot.submission = id;
    TarragonEvent::Results(snapshot)
}

#[test]
fn identical_queries_cannot_claim_another_launchers_rows_or_action() {
    let edit = &mut TextEdit::default();
    let (sender, commands) = async_channel::unbounded();
    let mut first = Session::new(sender.clone(), Default::default());
    let mut second = Session::new(sender, Default::default());
    let a = submit(&mut first, &commands, "same");
    let b = submit(&mut second, &commands, "same");
    assert_ne!(a, b);
    assert_eq!(second.event(results(a), edit), Change::None);
    assert!(second.page.snapshot.is_none());
    assert_eq!(first.event(results(a), edit), Change::Redraw);
    assert_eq!(first.activate(edit), Change::Redraw);
    let TarragonCommand::Select(selection) = commands.try_recv().unwrap() else {
        panic!("expected select")
    };
    assert_eq!(
        (
            selection.query_id.as_str(),
            selection.plugin.as_str(),
            selection.result_id.as_str(),
            selection.action.as_str()
        ),
        ("q", "test", "item", "run")
    );
    assert_eq!(selection.offer_id.as_deref(), Some("opaque"));
    assert!(selection.no_frecency);
    assert_eq!(first.activate(edit), Change::None);
    second.event(results(b), edit);
    second.activate(edit);
    let TarragonCommand::Select(other) = commands.try_recv().unwrap() else {
        panic!("expected second launcher to select")
    };
    assert_ne!(selection.owner, other.owner);
    let progress = TarragonEvent::Progress {
        owner: other.owner,
        message: "Working".into(),
    };
    assert_eq!(first.event(progress.clone(), edit), Change::None);
    assert_eq!(second.event(progress.clone(), edit), Change::Redraw);
    let done = TarragonEvent::Selection {
        owner: selection.owner,
        success: true,
        message: "done".into(),
        next: None,
    };
    assert_eq!(second.event(done.clone(), edit), Change::None);
    assert_eq!(first.event(done.clone(), edit), Change::Close);
    assert_eq!(first.event(done.clone(), edit), Change::None);
    drop(first);
    assert!(
        matches!(commands.try_recv(), Ok(TarragonCommand::Search(SearchChange::Forget(id))) if id == a)
    );
    assert!(commands.is_empty());
    assert_eq!(second.status(), "Working");
    let failure = TarragonEvent::Selection {
        owner: other.owner,
        success: false,
        message: "Failed".into(),
        next: None,
    };
    assert_eq!(second.event(failure, edit), Change::Redraw);
    assert_eq!(second.status(), "Failed");
}

#[test]
fn editing_invalidates_a_selection_even_if_the_query_is_repeated() {
    let edit = &mut TextEdit::default();
    let (sender, commands) = async_channel::unbounded();
    let mut session = Session::new(sender, Default::default());
    let first = submit(&mut session, &commands, "same");
    session.event(results(first), edit);
    session.activate(edit);
    let TarragonCommand::Select(old) = commands.try_recv().unwrap() else {
        panic!("expected select")
    };
    session.page.text.clear();
    session.invalidate();
    session.dispatch(crate::tarragon::ActionGate::default_for_test());
    assert!(
        matches!(commands.try_recv(), Ok(TarragonCommand::Search(SearchChange::Forget(id))) if id == first)
    );
    assert!(commands.is_empty());
    let second = submit(&mut session, &commands, "same");
    assert_ne!(first, second);
    assert_eq!(session.event(results(first), edit), Change::None);
    assert_eq!(session.activate(edit), Change::None);
    let late = TarragonEvent::Selection {
        owner: old.owner,
        success: true,
        message: "old".into(),
        next: None,
    };
    assert_eq!(session.event(late, edit), Change::None);
    session.event(results(second), edit);
    session.event(
        TarragonEvent::Connection {
            connected: false,
            message: None,
        },
        edit,
    );
    assert!(session.page.snapshot.is_none());
    assert_eq!(session.activate(edit), Change::None);
    assert!(commands.is_empty());
}

#[test]
fn scoped_action_preserves_the_live_parent_and_forgets_only_the_child_on_back() {
    let edit = &mut TextEdit::default();
    let (sender, commands) = async_channel::unbounded();
    let mut session = Session::new(sender, Default::default());
    let root = submit(&mut session, &commands, "same");
    let TarragonEvent::Results(mut snapshot) = results(root) else {
        unreachable!()
    };
    snapshot.list[0].actions = vec![
        serde_json::from_value(serde_json::json!({
            "name":"browse", "type":"open", "destination":{"plugin":"test","context":"series:1"}
        }))
        .unwrap(),
    ];
    session.event(TarragonEvent::Results(snapshot), edit);
    assert_eq!(session.activate(edit), Change::Query);
    session.invalidate();
    session.dispatch(crate::tarragon::ActionGate::default_for_test());
    let TarragonCommand::Search(SearchChange::Submit(child)) = commands.try_recv().unwrap() else {
        panic!("expected scoped query")
    };
    assert!(child.text.is_empty());
    let destination = child.destination.unwrap();
    assert_eq!(destination.issuer, "test");
    assert_eq!(destination.context.as_deref(), Some("series:1"));
    assert_eq!(session.event(results(root), edit), Change::None);
    assert!(session.page.snapshot.is_none());

    let TarragonEvent::Results(mut snapshot) = results(child.id) else {
        unreachable!()
    };
    snapshot.input.clear();
    snapshot.list[0].actions = vec![TarragonAction {
        name: "run".into(),
        ..Default::default()
    }];
    session.event(TarragonEvent::Results(snapshot), edit);
    session.activate(edit);
    let TarragonCommand::Select(selection) = commands.try_recv().unwrap() else {
        panic!("expected scoped action")
    };
    assert_eq!(selection.context.as_deref(), Some("series:1"));
    assert_eq!(
        session.event(
            TarragonEvent::Selection {
                owner: selection.owner,
                success: true,
                message: String::new(),
                next: Some(Navigation::Back)
            },
            edit
        ),
        Change::Text
    );
    assert!(
        matches!(commands.try_recv(), Ok(TarragonCommand::Search(SearchChange::Forget(id))) if id == child.id)
    );
    assert!(commands.is_empty());
    assert_eq!(session.page.text, "same");
    assert_eq!(session.page.snapshot.as_ref().unwrap().submission, root);
    assert!(!session.has_parent());
}

#[test]
fn refresh_keeps_the_row_index_and_clamps_it_after_removal() {
    let edit = &mut TextEdit::default();
    let (sender, commands) = async_channel::unbounded();
    let mut session = Session::new(sender, Default::default());
    let id = submit(&mut session, &commands, "same");
    let TarragonEvent::Results(mut snapshot) = results(id) else {
        unreachable!()
    };
    let mut other = snapshot.list[0].clone();
    other.id = "other".into();
    snapshot.list.push(other);
    session.event(TarragonEvent::Results(snapshot.clone()), edit);
    session.page.selected = 1;
    snapshot.list.swap(0, 1);
    session.event(TarragonEvent::Results(snapshot.clone()), edit);
    assert_eq!(session.page.selected, 1);
    assert_eq!(session.page.current().unwrap().list[1].id, "item");
    snapshot.list.pop();
    session.event(TarragonEvent::Results(snapshot), edit);
    assert_eq!(session.page.selected, 0);
    session.event(
        TarragonEvent::Reload {
            success: true,
            message: String::new(),
        },
        edit,
    );
    assert_eq!(session.status(), "TARRAGON RELOADED");
    assert!(commands.is_empty());
}

#[test]
fn grow_reverses_from_the_painted_level_and_honors_disabled_motion() {
    use super::{Grow, Transition};
    use crate::config::ShellConfig;
    use std::time::{Duration, Instant};
    let mut grow = Grow::open(&ShellConfig::default(), true);
    let mut now = Instant::now();
    // The first frame starts the clock, however late it is.
    assert!(grow.step(now) && grow.level == 0.);
    now += Duration::from_millis(60);
    assert!(grow.step(now) && grow.level > 0. && grow.level < 1.);
    let mid = grow.level;
    grow.retarget(0., Transition::LauncherClose, true);
    assert!(grow.step(now + Duration::from_secs(1)));
    assert!(grow.closing && grow.level == mid, "no jump on reversal");
    assert!(!grow.step(now + Duration::from_secs(5)) && grow.level == 0.);
    grow.retarget(1., Transition::LauncherOpen, false);
    assert!(!grow.animating() && grow.level == 1. && !grow.closing);
}

mod pane {
    use super::super::pane::{COLLAPSE_DELAY, Previewable::*, Reveal};
    use std::time::{Duration, Instant};

    #[test]
    fn opens_only_for_loaded_content_and_stays_closed_while_loading() {
        let (mut pane, t) = (Reveal::default(), Instant::now());
        assert_eq!(pane.update(t, No), None);
        assert_eq!(pane.update(t, Loading), None);
        assert!(!pane.open());
        assert_eq!(pane.update(t, Yes), Some(true));
        assert_eq!(pane.update(t, Yes), None);
    }

    #[test]
    fn collapse_waits_for_the_debounce_and_a_preview_cancels_it() {
        let (mut pane, t) = (Reveal::default(), Instant::now());
        pane.update(t, Yes);
        assert_eq!(pane.update(t, No), None);
        assert_eq!(pane.collapse_at(), Some(t + COLLAPSE_DELAY));
        // Scrolling past a plain row to another preview never pulses.
        assert_eq!(pane.update(t + COLLAPSE_DELAY / 2, Yes), None);
        assert_eq!(pane.collapse_at(), None);
        assert_eq!(pane.update(t + COLLAPSE_DELAY, No), None);
        assert_eq!(pane.collapse_at(), Some(t + COLLAPSE_DELAY * 2));
        let due = t + COLLAPSE_DELAY * 2;
        assert_eq!(pane.update(due - Duration::from_millis(1), No), None);
        assert_eq!(pane.update(due, No), Some(false));
        assert!(!pane.open());
    }

    #[test]
    fn loading_between_previews_holds_the_pane_open() {
        let (mut pane, t) = (Reveal::default(), Instant::now());
        pane.update(t, Yes);
        pane.update(t, No);
        assert_eq!(pane.update(t + Duration::from_secs(5), Loading), None);
        assert!(pane.open() && pane.collapse_at().is_none());
    }
}

#[test]
fn preview_focus_hands_typing_back_to_the_query() {
    let edits = |key, mods| super::belongs_to_query(&KeyEvent { key, mods });
    let text = |s: &str| Key::Text(s.into());
    assert!(edits(text("a"), Mods::NONE));
    assert!(edits(text("A"), Mods::SHIFT));
    assert!(edits(Key::Backspace, Mods::NONE));
    assert!(!edits(Key::Command('c'), Mods::CMD));
    assert!(!edits(text("a"), Mods::ALT));
    assert!(!edits(Key::Enter, Mods::NONE));
    assert!(!edits(Key::Escape, Mods::NONE));
}
