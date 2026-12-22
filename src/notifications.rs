//! A minimal `org.freedesktop.Notifications` server.
//!
//! Runs on its own thread with a dedicated `glib::MainContext`, the same
//! shape as `media::start_listener`'s MPRIS watcher: a `gio::DBusConnection`
//! is opened, a small object is exported on it, and updates are forwarded to
//! the GTK main thread over an `async_channel`. Unlike the MPRIS listener
//! this side also *serves* method calls (`Notify`, `CloseNotification`, ...)
//! instead of only subscribing to signals, and accepts a second channel of
//! commands so the UI can ask it to emit `NotificationClosed`/`ActionInvoked`
//! signals back onto the bus.
//!
//! Only one process can own the `org.freedesktop.Notifications` name at a
//! time. If another notification daemon (dunst, mako, ...) already owns it,
//! `bus_own_name_on_connection` simply never reports acquisition here; the
//! object is still registered locally, but senders addressing the well-known
//! name keep talking to whichever daemon got there first, exactly like two
//! competing daemons launched by hand.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    thread,
};

use anyhow::{Context, Result};
use async_channel::{Receiver, Sender};
use glib::variant::ToVariant;
use log::{debug, warn};

use crate::state::{
    Notification, NotificationAction, NotificationIdentity, NotificationTimeout, Urgency,
};

const BUS_NAME: &str = "org.freedesktop.Notifications";
const OBJECT_PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";

const INTROSPECTION_XML: &str = r#"
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="GetCapabilities">
      <arg direction="out" name="capabilities" type="as"/>
    </method>
    <method name="Notify">
      <arg direction="in" name="app_name" type="s"/>
      <arg direction="in" name="replaces_id" type="u"/>
      <arg direction="in" name="app_icon" type="s"/>
      <arg direction="in" name="summary" type="s"/>
      <arg direction="in" name="body" type="s"/>
      <arg direction="in" name="actions" type="as"/>
      <arg direction="in" name="hints" type="a{sv}"/>
      <arg direction="in" name="expire_timeout" type="i"/>
      <arg direction="out" name="id" type="u"/>
    </method>
    <method name="CloseNotification">
      <arg direction="in" name="id" type="u"/>
    </method>
    <method name="GetServerInformation">
      <arg direction="out" name="name" type="s"/>
      <arg direction="out" name="vendor" type="s"/>
      <arg direction="out" name="version" type="s"/>
      <arg direction="out" name="spec_version" type="s"/>
    </method>
    <signal name="NotificationClosed">
      <arg name="id" type="u"/>
      <arg name="reason" type="u"/>
    </signal>
    <signal name="ActionInvoked">
      <arg name="id" type="u"/>
      <arg name="action_key" type="s"/>
    </signal>
  </interface>
</node>
"#;

/// Why a notification stopped being shown, in the numbering
/// `org.freedesktop.Notifications` assigns to `NotificationClosed`'s
/// `reason` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Expired = 1,
    Dismissed = 2,
    ClosedByCall = 3,
}

#[derive(Debug, Clone)]
pub enum NotificationEvent {
    Show(Notification),
    Closed {
        target: NotificationIdentity,
        reason: CloseReason,
    },
}

/// Requests sent from the GTK main thread back to the D-Bus worker thread,
/// validated against the exact live delivery before emitting signals.
/// Closures are reconciled back to GTK with the same revision, including
/// non-resident action closures owned atomically by the worker.
#[derive(Debug, Clone)]
pub enum NotificationCommand {
    Scoped(crate::tarragon::ActionPermit, Box<NotificationCommand>),
    Close {
        target: NotificationIdentity,
        reason: CloseReason,
    },
    InvokeAction {
        target: NotificationIdentity,
        action_key: String,
    },
}

pub(crate) fn format_inhibition_remaining(duration: std::time::Duration) -> String {
    let seconds = duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() != 0));
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let total_minutes = seconds.div_ceil(60);
    if total_minutes < 60 {
        return format!("{total_minutes}m");
    }
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;
    if hours < 24 {
        return if minutes == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {minutes}m")
        };
    }
    let hours = total_minutes.div_ceil(60);
    let days = hours / 24;
    let hours = hours % 24;
    if hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d {hours}h")
    }
}

#[derive(Debug, PartialEq)]
enum CommandEffect {
    Action(NotificationIdentity, String),
    Closed(NotificationIdentity, CloseReason),
}

struct NotificationIds {
    next_id: Cell<u32>,
    revision: Cell<u64>,
}

/// Resolve and mutate one command atomically on the worker context. No
/// callback or queued UI command can close a replacement between invocation
/// and closure, and stale commands cannot act on a reused notification ID.
fn apply_command(
    live: &mut HashMap<u32, Notification>,
    command: NotificationCommand,
) -> Vec<CommandEffect> {
    if let NotificationCommand::Scoped(permit, command) = command {
        if matches!(*command, NotificationCommand::Scoped(..)) {
            return Vec::new();
        }
        return permit
            .if_current(|| apply_command(live, *command))
            .unwrap_or_default();
    }
    let target = match &command {
        NotificationCommand::Scoped(..) => unreachable!(),
        NotificationCommand::Close { target, .. }
        | NotificationCommand::InvokeAction { target, .. } => *target,
    };
    let Some(notification) = live
        .get(&target.id)
        .filter(|notification| notification.identity() == target)
    else {
        return Vec::new();
    };
    match command {
        NotificationCommand::Scoped(..) => unreachable!(),
        NotificationCommand::Close { reason, .. } => {
            live.remove(&target.id);
            vec![CommandEffect::Closed(target, reason)]
        }
        NotificationCommand::InvokeAction { action_key, .. } => {
            if !notification
                .actions
                .iter()
                .any(|action| action.key == action_key)
            {
                return Vec::new();
            }
            let resident = notification.resident;
            let mut effects = vec![CommandEffect::Action(target, action_key)];
            if !resident {
                live.remove(&target.id);
                effects.push(CommandEffect::Closed(target, CloseReason::Dismissed));
            }
            effects
        }
    }
}

/// Starts the notification server thread and returns a sender for
/// [`NotificationCommand`]s the UI can use to talk back to it.
///
/// Test isolation deliberately does not call this function. That is stronger
/// than merely disabling notification rendering: this function connects to
/// the session bus and registers the shared
/// `org.freedesktop.Notifications` name.
///
/// Failures (no session bus, malformed introspection XML, the name already
/// being owned) are logged from the worker thread rather than surfaced here,
/// matching `media::start_listener`/`weather::start_poller`: a daemon that
/// cannot serve notifications should still start normally.
pub fn start_server(
    events: Sender<NotificationEvent>,
) -> (Sender<NotificationCommand>, thread::JoinHandle<()>) {
    let (command_sender, command_receiver) = async_channel::unbounded();
    let handle = thread::spawn(move || {
        let context = glib::MainContext::new();
        let result = context.with_thread_default(|| run_server(&context, events, command_receiver));
        match result {
            Ok(Err(error)) => warn!("notification server stopped: {error:#}"),
            Err(error) => warn!("failed to create the notification D-Bus context: {error}"),
            Ok(Ok(())) => {}
        }
    });
    (command_sender, handle)
}

fn run_server(
    context: &glib::MainContext,
    events: Sender<NotificationEvent>,
    commands: Receiver<NotificationCommand>,
) -> Result<()> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    let node_info = gio::DBusNodeInfo::for_xml(INTROSPECTION_XML)
        .context("failed to parse the notifications introspection XML")?;
    let interface_info = node_info
        .lookup_interface(INTERFACE)
        .context("notifications interface missing from introspection XML")?;

    let ids = Rc::new(NotificationIds {
        next_id: Cell::new(1),
        revision: Cell::new(0),
    });
    let live = Rc::new(RefCell::new(HashMap::<u32, Notification>::new()));
    let method_live = live.clone();
    let method_events = events.clone();
    let registration = connection
        .register_object(OBJECT_PATH, &interface_info)
        .method_call(
            move |connection, _sender, _path, _interface, method, parameters, invocation| {
                handle_method_call(
                    &connection,
                    method,
                    &parameters,
                    invocation,
                    &method_events,
                    &ids,
                    &method_live,
                );
            },
        )
        .build()
        .context("failed to register the notifications D-Bus object")?;

    let _owner = gio::bus_own_name_on_connection(
        &connection,
        BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        |_, name| debug!("acquired the {name} D-Bus name"),
        |_, name| {
            warn!(
                "could not acquire the {name} D-Bus name; another notification daemon is likely already running"
            );
        },
    );

    let signal_connection = connection.clone();
    context.spawn_local(async move {
        while let Ok(command) = commands.recv().await {
            let effects = apply_command(&mut live.borrow_mut(), command);
            for effect in effects {
                match effect {
                    CommandEffect::Closed(target, reason) => {
                        emit_closed(&signal_connection, target.id, reason);
                        let _ = events.try_send(NotificationEvent::Closed { target, reason });
                    }
                    CommandEffect::Action(target, action_key) => {
                        let _ = signal_connection.emit_signal(
                            None,
                            OBJECT_PATH,
                            INTERFACE,
                            "ActionInvoked",
                            Some(&(target.id, action_key).to_variant()),
                        );
                    }
                }
            }
        }
    });

    let main_loop = glib::MainLoop::new(Some(context), false);
    main_loop.run();
    connection.unregister_object(registration).ok();
    Ok(())
}

fn emit_closed(connection: &gio::DBusConnection, id: u32, reason: CloseReason) {
    let _ = connection.emit_signal(
        None,
        OBJECT_PATH,
        INTERFACE,
        "NotificationClosed",
        Some(&(id, reason as u32).to_variant()),
    );
}

fn handle_method_call(
    connection: &gio::DBusConnection,
    method: &str,
    parameters: &glib::Variant,
    invocation: gio::DBusMethodInvocation,
    events: &Sender<NotificationEvent>,
    ids: &NotificationIds,
    live: &RefCell<HashMap<u32, Notification>>,
) {
    match method {
        "Notify" => handle_notify(parameters, invocation, events, ids, live),
        "CloseNotification" => {
            let Some((id,)) = parameters.get::<(u32,)>() else {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "CloseNotification expects a single uint32 id",
                );
                return;
            };
            invocation.return_value(None);
            let Some(notification) = live.borrow_mut().remove(&id) else {
                return;
            };
            emit_closed(connection, id, CloseReason::ClosedByCall);
            let _ = events.try_send(NotificationEvent::Closed {
                target: notification.identity(),
                reason: CloseReason::ClosedByCall,
            });
        }
        "GetCapabilities" => {
            let capabilities = vec![
                "body".to_owned(),
                "actions".to_owned(),
                "persistence".to_owned(),
            ];
            invocation.return_value(Some(&(capabilities,).to_variant()));
        }
        "GetServerInformation" => {
            invocation.return_value(Some(
                &("mithshell", "mithrel", env!("CARGO_PKG_VERSION"), "1.2").to_variant(),
            ));
        }
        other => {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("unknown method {other}"),
            );
        }
    }
}

fn handle_notify(
    parameters: &glib::Variant,
    invocation: gio::DBusMethodInvocation,
    events: &Sender<NotificationEvent>,
    ids: &NotificationIds,
    live: &RefCell<HashMap<u32, Notification>>,
) {
    type NotifyArgs = (
        String,
        u32,
        String,
        String,
        String,
        Vec<String>,
        HashMap<String, glib::Variant>,
        i32,
    );
    let Some((app_name, replaces_id, app_icon, summary, body, raw_actions, hints, expire_timeout)) =
        parameters.get::<NotifyArgs>()
    else {
        invocation.return_dbus_error(
            "org.freedesktop.DBus.Error.InvalidArgs",
            "malformed Notify call",
        );
        return;
    };

    let id = if replaces_id != 0 && live.borrow().contains_key(&replaces_id) {
        replaces_id
    } else {
        let id = ids.next_id.get();
        ids.next_id.set(id.wrapping_add(1).max(1));
        id
    };

    let urgency = hints
        .get("urgency")
        .and_then(|value| value.get::<u8>())
        .map_or(Urgency::Normal, Urgency::from_hint_byte);
    let app_icon = Some(app_icon)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            hints
                .get("image-path")
                .or_else(|| hints.get("image_path"))
                .and_then(|value| value.get::<String>())
        });
    let timeout = match expire_timeout {
        0 => NotificationTimeout::Never,
        value if value > 0 => NotificationTimeout::Millis(value as u64),
        _ => NotificationTimeout::Default,
    };

    let notification = Notification {
        id,
        revision: ids
            .revision
            .get()
            .checked_add(1)
            .expect("notification revision exhausted"),
        app_name,
        app_icon,
        summary,
        body,
        urgency,
        actions: parse_actions(&raw_actions),
        timeout,
        resident: hints
            .get("resident")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(false),
        transient: hints
            .get("transient")
            .and_then(|value| value.get::<bool>())
            .unwrap_or(false),
        received_at_unix_seconds: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };

    invocation.return_value(Some(&(id,).to_variant()));
    ids.revision.set(notification.revision);
    live.borrow_mut().insert(id, notification.clone());
    let _ = events.try_send(NotificationEvent::Show(notification));
}

const MAX_ACTIONS: usize = 32;

/// The `actions` array alternates `key`, `label` pairs. A trailing unpaired
/// entry (a malformed call) is dropped rather than panicking.
/// Every view builds a button per action, so an absurd number of them would stall the shell.
fn parse_actions(raw: &[String]) -> Vec<NotificationAction> {
    let mut seen = std::collections::HashSet::new();
    raw.as_chunks::<2>()
        .0
        .iter()
        .filter(|pair| !pair[0].is_empty() && seen.insert(pair[0].clone()))
        .map(|pair| NotificationAction {
            key: pair[0].clone(),
            label: pair[1].clone(),
        })
        .take(MAX_ACTIONS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(revision: u64, resident: bool) -> Notification {
        Notification {
            id: 7,
            revision,
            app_name: "test".into(),
            app_icon: None,
            summary: "summary".into(),
            body: String::new(),
            urgency: Urgency::Normal,
            actions: parse_actions(&["default".into(), "Open".into()]),
            timeout: NotificationTimeout::Default,
            resident,
            transient: false,
            received_at_unix_seconds: 0,
        }
    }

    #[test]
    fn worker_rejects_old_revision_close_and_same_key_invoke() {
        let old = notification(1, false);
        let replacement = notification(2, false);
        let mut live = HashMap::from([(7, replacement.clone())]);
        for command in [
            NotificationCommand::Close {
                target: old.identity(),
                reason: CloseReason::Dismissed,
            },
            NotificationCommand::Close {
                target: old.identity(),
                reason: CloseReason::Expired,
            },
            NotificationCommand::InvokeAction {
                target: old.identity(),
                action_key: "default".into(),
            },
        ] {
            assert!(apply_command(&mut live, command).is_empty());
            assert_eq!(live[&7], replacement);
        }
    }

    #[test]
    fn worker_nonresident_action_and_close_are_one_revision_atomic_operation() {
        let old = notification(1, false);
        let mut live = HashMap::from([(7, old.clone())]);
        let invoke = NotificationCommand::InvokeAction {
            target: old.identity(),
            action_key: "default".into(),
        };
        assert_eq!(
            apply_command(&mut live, invoke.clone()),
            vec![
                CommandEffect::Action(old.identity(), "default".into()),
                CommandEffect::Closed(old.identity(), CloseReason::Dismissed),
            ]
        );
        assert!(live.is_empty());
        let replacement = notification(2, false);
        live.insert(7, replacement.clone());
        assert!(apply_command(&mut live, invoke).is_empty());
        assert_eq!(live[&7], replacement);
    }

    #[test]
    fn worker_revokes_old_user_commands_but_accepts_fresh_and_passive_commands() {
        let gate = std::sync::Arc::new(crate::tarragon::ActionGate::default());
        let item = notification(1, true);
        let target = item.identity();
        let mut live = HashMap::from([(7, item)]);
        let action = || {
            NotificationCommand::Scoped(
                gate.permit(),
                Box::new(NotificationCommand::InvokeAction {
                    target,
                    action_key: "default".into(),
                }),
            )
        };
        let queued = action();
        gate.set_locked(true);
        assert!(apply_command(&mut live, queued.clone()).is_empty());
        gate.set_locked(false);
        assert!(apply_command(&mut live, queued).is_empty());
        assert_eq!(
            apply_command(&mut live, action()),
            [CommandEffect::Action(target, "default".into())]
        );
        gate.set_locked(true);
        assert_eq!(
            apply_command(
                &mut live,
                NotificationCommand::Close {
                    target,
                    reason: CloseReason::Expired
                }
            ),
            [CommandEffect::Closed(target, CloseReason::Expired)]
        );
    }

    #[test]
    fn worker_resident_actions_repeat_only_on_the_current_revision() {
        let resident = notification(1, true);
        let mut live = HashMap::from([(7, resident.clone())]);
        for _ in 0..2 {
            assert_eq!(
                apply_command(
                    &mut live,
                    NotificationCommand::InvokeAction {
                        target: resident.identity(),
                        action_key: "default".into(),
                    }
                ),
                vec![CommandEffect::Action(resident.identity(), "default".into())]
            );
            assert_eq!(live[&7], resident);
        }
    }

    #[test]
    fn pairs_actions_and_drops_a_trailing_unpaired_key() {
        let actions = parse_actions(&[
            "default".to_owned(),
            "Open".to_owned(),
            "reply".to_owned(),
            "Reply".to_owned(),
            "dangling".to_owned(),
        ]);
        assert_eq!(
            actions,
            vec![
                NotificationAction {
                    key: "default".into(),
                    label: "Open".into()
                },
                NotificationAction {
                    key: "reply".into(),
                    label: "Reply".into()
                },
            ]
        );
    }

    #[test]
    fn caps_the_number_of_actions() {
        let raw: Vec<String> = (0..2 * 1000).map(|index| (index / 2).to_string()).collect();
        let actions = parse_actions(&raw);
        assert_eq!(actions.len(), MAX_ACTIONS);
        assert_eq!(actions[0].key, "0");
    }

    #[test]
    fn ignores_empty_and_duplicate_action_keys() {
        let actions = parse_actions(&[
            "".into(),
            "Invalid".into(),
            "reply".into(),
            "Reply".into(),
            "reply".into(),
            "Duplicate".into(),
        ]);
        assert_eq!(
            actions,
            vec![NotificationAction {
                key: "reply".into(),
                label: "Reply".into()
            }]
        );
    }
}
