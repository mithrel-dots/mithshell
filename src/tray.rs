//! System tray (`org.kde.StatusNotifierItem`/`StatusNotifierWatcher`) support.
//!
//! Wayland compositors (Hyprland included) don't provide a system tray on
//! their own the way X11 window managers historically brokered the
//! freedesktop "systray" protocol; instead, tray-aware apps publish a
//! `org.kde.StatusNotifierItem` object on the session bus and expect some
//! host to render it, and a `StatusNotifierWatcher` service to broker
//! between items and hosts. Nothing on a bare wlroots session normally
//! provides that watcher, so -- like most other Wayland status bars --
//! mithshell provides both roles itself: it tries to become the watcher,
//! and always registers itself as a host against whichever process ends up
//! owning it (itself, most of the time; another bar's watcher, if one
//! happens to already be running).
//!
//! Runs on its own thread with a dedicated `glib::MainContext`, the same
//! shape as `notifications::start_server`: one `gio::DBusConnection` serves
//! the watcher object, subscribes to per-item property/signal traffic, and
//! forwards a fresh item snapshot down `Sender<Vec<TrayItem>>` whenever
//! anything changes -- mirroring `media::start_listener`'s
//! `Sender<Option<MediaState>>` exactly. User-initiated actions
//! (`Activate`, scrolling, menu clicks, ...) are separate synchronous
//! functions below, called from a freshly opened connection, the same way
//! `media::play_pause`/`next`/`previous` work; fetching a context menu's
//! layout is the one exception with a reply, handled entirely within
//! `ui::island` via its own throwaway thread rather than routed through
//! here, since the result only matters to the specific button that
//! triggered it.

use std::{
    cell::Cell,
    cell::RefCell,
    collections::HashMap,
    io::Cursor,
    rc::Rc,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use async_channel::Sender;
use gio::prelude::*;
use glib::variant::ToVariant;
use log::{debug, warn};

use crate::state::{TrayIcon, TrayItem, TrayMenuItem, TrayPixmap, TrayStatus, TrayToggle};

const WATCHER_BUS_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_OBJECT_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";
const ITEM_INTERFACE: &str = "org.kde.StatusNotifierItem";
/// Older items sometimes still expose the pre-KDE-adoption interface name.
const ITEM_INTERFACE_FALLBACK: &str = "org.freedesktop.StatusNotifierItem";
const MENU_INTERFACE: &str = "com.canonical.dbusmenu";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
/// Path assumed for an item registered with just a bus name, per the
/// original convention (and what most toolkits' tray libraries still do).
const DEFAULT_ITEM_PATH: &str = "/StatusNotifierItem";

const WATCHER_INTROSPECTION_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierWatcher">
    <method name="RegisterStatusNotifierItem">
      <arg direction="in" name="service" type="s"/>
    </method>
    <method name="RegisterStatusNotifierHost">
      <arg direction="in" name="service" type="s"/>
    </method>
    <property name="RegisteredStatusNotifierItems" type="as" access="read"/>
    <property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
    <property name="ProtocolVersion" type="i" access="read"/>
    <signal name="StatusNotifierItemRegistered">
      <arg name="service" type="s"/>
    </signal>
    <signal name="StatusNotifierItemUnregistered">
      <arg name="service" type="s"/>
    </signal>
    <signal name="StatusNotifierHostRegistered"/>
    <signal name="StatusNotifierHostUnregistered"/>
  </interface>
</node>
"#;

// A replacement may be requested before cancellation finishes. Keep all
// connection setup and teardown serialized off the GTK thread, including
// workers canceled before they get their turn.
static WORKER_ACTIVE: Mutex<bool> = Mutex::new(false);
static WORKER_CHANGED: Condvar = Condvar::new();

struct WorkerLease;

impl WorkerLease {
    fn acquire(cancellation: &gio::Cancellable) -> Option<Self> {
        let mut active = WORKER_ACTIVE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while *active {
            if cancellation.is_cancelled() {
                return None;
            }
            // Cancellation notifies without acquiring a GTK-side mutex. The
            // timeout also closes the check/wait lost-notification window.
            active = WORKER_CHANGED
                .wait_timeout(active, Duration::from_millis(25))
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        if cancellation.is_cancelled() {
            return None;
        }
        *active = true;
        Some(Self)
    }
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        *WORKER_ACTIVE
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = false;
        WORKER_CHANGED.notify_all();
    }
}

/// Dropping cancels setup and in-flight calls without joining the GTK thread.
pub struct Listener {
    stop: Sender<()>,
    cancellation: gio::Cancellable,
    #[cfg(test)]
    finished: Option<std::sync::mpsc::Receiver<()>>,
}

impl Listener {
    pub(crate) fn spawn(
        run: impl FnOnce(gio::Cancellable, async_channel::Receiver<()>) + Send + 'static,
    ) -> Self {
        let (stop, stopped) = async_channel::bounded(1);
        let (done, finished) = std::sync::mpsc::channel();
        let cancellation = gio::Cancellable::new();
        let worker_cancellation = cancellation.clone();
        thread::spawn(move || {
            if let Some(_lease) = WorkerLease::acquire(&worker_cancellation) {
                run(worker_cancellation, stopped);
            }
            let _ = done.send(());
        });
        #[cfg(not(test))]
        drop(finished);
        Self {
            stop,
            cancellation,
            #[cfg(test)]
            finished: Some(finished),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let _ = self.stop.try_send(());
        WORKER_CHANGED.notify_all();
    }
}

/// Starts the tray listener. Failures are logged from the worker so an
/// unavailable session bus does not prevent the daemon from starting.
pub fn start_listener(sender: Sender<Vec<TrayItem>>) -> Listener {
    Listener::spawn(move |cancellation, stopped| {
        let context = glib::MainContext::new();
        let result = context.with_thread_default(|| run(&context, sender, stopped, &cancellation));
        match result {
            Ok(Err(_)) if cancellation.is_cancelled() => {}
            Ok(Err(error)) => warn!("tray listener stopped: {error:#}"),
            Err(error) => warn!("failed to create the tray D-Bus context: {error}"),
            Ok(Ok(())) => {}
        }
    })
}

fn run(
    context: &glib::MainContext,
    sender: Sender<Vec<TrayItem>>,
    stopped: async_channel::Receiver<()>,
    cancellation: &gio::Cancellable,
) -> Result<()> {
    // A private connection releases our host identity on disable without
    // closing the process-wide shared bus connection used by other services.
    let address = gio::dbus_address_get_for_bus_sync(gio::BusType::Session, Some(cancellation))?;
    run_at_address(
        context,
        sender,
        stopped,
        cancellation,
        &address,
        |_, _, _| {},
    )
}

fn run_at_address(
    context: &glib::MainContext,
    sender: Sender<Vec<TrayItem>>,
    stopped: async_channel::Receiver<()>,
    cancellation: &gio::Cancellable,
    address: &str,
    acquired: impl Fn(&gio::DBusConnection, &Rc<HostRegistry>, &Rc<WatcherRegistry>) + 'static,
) -> Result<()> {
    let connection = gio::DBusConnection::for_address_sync(
        address,
        gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
            | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
        None::<&gio::DBusAuthObserver>,
        Some(cancellation),
    )
    .context("failed to connect to the session D-Bus")?;
    let transport = connection
        .stream()
        .downcast::<gio::SocketConnection>()
        .map_err(|_| anyhow::anyhow!("tray D-Bus transport is not a cancellable socket"))?;

    let watcher = Rc::new(WatcherRegistry::default());
    let watcher_registration = match install_watcher_object(&connection, watcher.clone()) {
        Ok(registration) => Some(registration),
        Err(error) => {
            warn!("could not register the local tray watcher object: {error:#}");
            None
        }
    };
    let host = Rc::new(HostRegistry::new(
        connection.clone(),
        sender,
        cancellation.clone(),
        watcher.clone(),
    ));
    // `watch_watcher` covers the general case (an external watcher, or a
    // future ownership transfer) by reacting to `NameOwnerChanged`. It
    // can't be relied on for our *own* acquisition below, though: this
    // whole function runs before `main_loop.run()` ever starts pumping the
    // connection, so nothing here is actually sent/delivered yet --
    // `bus_own_name_on_connection`'s queued `RequestName` and
    // `watch_watcher`'s queued `AddMatch` race once the loop does start,
    // and if our own acquisition signal lands before the `AddMatch` takes
    // effect on the bus daemon, it's simply never delivered to us. Calling
    // `on_watcher_appeared` straight from `name_acquired` sidesteps that
    // race entirely (`add_item`/`WatcherLink` are idempotent, so it's safe
    // even if `watch_watcher` *also* catches the same transition).
    let watch = watch_watcher(host.clone());
    let name_acquired_host = host.clone();
    let owner = gio::bus_own_name_on_connection(
        &connection,
        WATCHER_BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |connection, name| {
            debug!("acquired the {name} D-Bus name; hosting the system tray watcher");
            let owner = connection
                .unique_name()
                .map_or_else(String::new, |name| name.to_string());
            on_watcher_appeared(&connection, &owner, &name_acquired_host);
            acquired(
                &connection,
                &name_acquired_host,
                &name_acquired_host.local_watcher,
            );
        },
        |_, _| {},
    );

    let main_loop = glib::MainLoop::new(Some(context), false);
    let stop_loop = main_loop.clone();
    context.spawn_local(async move {
        let _ = stopped.recv().await;
        stop_loop.quit();
    });
    main_loop.run();
    // Explicitly break callback/Rc cycles before dropping the connection.
    watcher.stopping.set(true);
    drop(watch);
    gio::bus_unown_name(owner);
    if let Some(registration) = watcher_registration {
        let _ = connection.unregister_object(registration);
    }
    watcher.item_watches.borrow_mut().clear();
    host.clear();
    // Do not wait for peer cooperation during teardown. Closing the private
    // socket releases the bus name/host identity before the WorkerLease ends.
    // The connection is always backed by GIO's socket transport here.
    let _ = transport.socket().close();
    let _ = connection.close_sync(Some(cancellation));
    drop(host);
    drop(watcher);
    drop(connection);
    drain_callback_destruction(context);
    Ok(())
}

/// GIO's unsubscribe contract requires iteration through a lower-than-default
/// priority idle scheduled AFTER unsubscription. Closing the transport alone
/// does not release closures queued on this context. This barrier never waits
/// for peer I/O: the socket is closed, calls are canceled, and shutdown guards
/// prevent queued callbacks from registering new work. Keep the WorkerLease
/// until the barrier has dispatched all the finite, deferred destruction.
fn drain_callback_destruction(context: &glib::MainContext) {
    let cleanup = glib::MainLoop::new(Some(context), false);
    let complete = cleanup.clone();
    let barrier = glib::idle_source_new(
        Some("tray-callback-cleanup"),
        glib::Priority::LOW,
        move || {
            complete.quit();
            glib::ControlFlow::Break
        },
    );
    barrier.attach(Some(context));
    cleanup.run();
}

// --- Watcher role: broker `RegisterStatusNotifierItem`/`RegisterStatusNotifierHost` ---

#[derive(Default)]
struct WatcherRegistry {
    items: RefCell<Vec<String>>,
    item_watches: RefCell<HashMap<String, gio::SignalSubscription>>,
    hosts: Cell<u32>,
    stopping: Cell<bool>,
}

impl WatcherRegistry {
    fn register_item(
        self: &Rc<Self>,
        connection: &gio::DBusConnection,
        sender: Option<&str>,
        service: String,
    ) {
        if self.stopping.get() {
            return;
        }
        let (bus_name, object_path) = split_service(&service, sender);
        if !gio::dbus_is_name(&bus_name) || !glib::Variant::is_object_path(&object_path) {
            return;
        }
        // Many items (ayatana/appindicator-based ones especially: Spotify,
        // Steam, nm-applet, blueman, ...) call `RegisterStatusNotifierItem`
        // with just their bare object path, relying on the *caller's* bus
        // name (only available here, from the method call's sender) for
        // the rest. Normalizing to a self-contained `busname` or
        // `busname/path` string before storing/emitting it means every
        // host -- including our own -- can resolve it later purely from
        // `RegisteredStatusNotifierItems`/the registration signal, without
        // needing to have observed the original call itself.
        let service = normalize_service(&bus_name, &object_path);
        if self
            .items
            .borrow()
            .iter()
            .any(|existing| existing == &service)
        {
            return;
        }
        self.items.borrow_mut().push(service.clone());

        let registry = self.clone();
        let watch_service = service.clone();
        let watch = watch_owner_loss(connection, &bus_name, move |connection, _, _, _| {
            registry.unregister_item(connection, &watch_service);
        });
        self.item_watches
            .borrow_mut()
            .insert(service.clone(), watch);

        let _ = connection.emit_signal(
            None,
            WATCHER_OBJECT_PATH,
            WATCHER_INTERFACE,
            "StatusNotifierItemRegistered",
            Some(&(service,).to_variant()),
        );
    }

    fn unregister_item(self: &Rc<Self>, connection: &gio::DBusConnection, service: &str) {
        let removed = {
            let mut items = self.items.borrow_mut();
            let before = items.len();
            items.retain(|existing| existing != service);
            items.len() != before
        };
        // Dropping the subscription unsubscribes it.
        self.item_watches.borrow_mut().remove(service);
        if removed {
            let _ = connection.emit_signal(
                None,
                WATCHER_OBJECT_PATH,
                WATCHER_INTERFACE,
                "StatusNotifierItemUnregistered",
                Some(&(service.to_owned(),).to_variant()),
            );
        }
    }
}

/// Reports both disconnects and direct transfers away from the old owner.
///
/// Stands in for `gio::bus_watch_name_on_connection`, whose `WatcherId`
/// return type is unfortunately unnameable from outside the `gio` crate in
/// the version this project pins: it collides with a second, unrelated
/// `WatcherId` also re-exported at the crate root (from
/// `gio::dbus_connection`), and the latter wins name resolution, so a field
/// or return type declared `gio::WatcherId` never actually type-checks
/// against what `bus_watch_name_on_connection` returns.
/// `gio::SignalSubscription` doesn't have that problem, and conveniently
/// already unsubscribes itself on drop.
fn watch_owner_loss(
    connection: &gio::DBusConnection,
    bus_name: &str,
    on_loss: impl Fn(&gio::DBusConnection, &str, &str, &str) + 'static,
) -> gio::SignalSubscription {
    connection.subscribe_to_signal(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        Some("/org/freedesktop/DBus"),
        Some(bus_name),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((name, old, new)) = signal.parameters.get::<(String, String, String)>()
                && !old.is_empty()
            {
                on_loss(signal.connection, &name, &old, &new);
            }
        },
    )
}

/// The unique bus name currently owning `name`, if any.
fn current_name_owner(
    connection: &gio::DBusConnection,
    name: &str,
    cancellation: &gio::Cancellable,
) -> Option<String> {
    let reply = connection
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetNameOwner",
            Some(&(name,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1_000,
            Some(cancellation),
        )
        .ok()?;
    reply.get::<(String,)>().map(|(owner,)| owner)
}

fn install_watcher_object(
    connection: &gio::DBusConnection,
    registry: Rc<WatcherRegistry>,
) -> Result<gio::RegistrationId> {
    let node_info = gio::DBusNodeInfo::for_xml(WATCHER_INTROSPECTION_XML)
        .context("failed to parse the tray watcher introspection XML")?;
    let interface_info = node_info
        .lookup_interface(WATCHER_INTERFACE)
        .context("tray watcher interface missing from introspection XML")?;

    let method_registry = registry.clone();
    let property_registry = registry;
    connection
        .register_object(WATCHER_OBJECT_PATH, &interface_info)
        .method_call(
            move |connection, sender, _path, _interface, method, parameters, invocation| {
                handle_watcher_method(
                    &connection,
                    sender,
                    method,
                    &parameters,
                    invocation,
                    &method_registry,
                );
            },
        )
        .property(move |_connection, _sender, _path, _interface, property| {
            watcher_property(&property_registry, property)
        })
        .build()
        .context("failed to register the tray watcher D-Bus object")
}

fn handle_watcher_method(
    connection: &gio::DBusConnection,
    sender: Option<&str>,
    method: &str,
    parameters: &glib::Variant,
    invocation: gio::DBusMethodInvocation,
    registry: &Rc<WatcherRegistry>,
) {
    if registry.stopping.get() {
        invocation.return_dbus_error(
            "org.freedesktop.DBus.Error.Disconnected",
            "tray watcher is stopping",
        );
        return;
    }
    match method {
        "RegisterStatusNotifierItem" => {
            let Some((service,)) = parameters.get::<(String,)>() else {
                invocation.return_dbus_error(
                    "org.freedesktop.DBus.Error.InvalidArgs",
                    "RegisterStatusNotifierItem expects a single string",
                );
                return;
            };
            invocation.return_value(None);
            registry.register_item(connection, sender, service);
        }
        "RegisterStatusNotifierHost" => {
            invocation.return_value(None);
            registry.hosts.set(registry.hosts.get().saturating_add(1));
            let _ = connection.emit_signal(
                None,
                WATCHER_OBJECT_PATH,
                WATCHER_INTERFACE,
                "StatusNotifierHostRegistered",
                None,
            );
        }
        other => {
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!("unknown method {other}"),
            );
        }
    }
}

fn watcher_property(registry: &Rc<WatcherRegistry>, property: &str) -> glib::Variant {
    match property {
        "IsStatusNotifierHostRegistered" => (registry.hosts.get() > 0).to_variant(),
        "ProtocolVersion" => 0i32.to_variant(),
        _ => registry.items.borrow().clone().to_variant(),
    }
}

/// Splits a `RegisterStatusNotifierItem`/registered-items entry into a bus
/// name and object path. Well-behaved items just pass their own bus name
/// (object path defaults to `/StatusNotifierItem`); others pass
/// `"busname/object/path"` for a non-default path, or (rarely) a bare
/// `"/object/path"` meaning "on the calling connection".
fn split_service(service: &str, sender: Option<&str>) -> (String, String) {
    if let Some(rest) = service.strip_prefix('/') {
        return (sender.unwrap_or_default().to_owned(), format!("/{rest}"));
    }
    match service.find('/') {
        Some(index) => (service[..index].to_owned(), service[index..].to_owned()),
        None => (service.to_owned(), DEFAULT_ITEM_PATH.to_owned()),
    }
}

/// The inverse of `split_service`: a self-contained registration string
/// that round-trips back to `(bus_name, object_path)` through it without
/// needing a `sender` -- `bus_name` alone when `object_path` is the
/// default, `"busname/object/path"` otherwise.
fn normalize_service(bus_name: &str, object_path: &str) -> String {
    if object_path == DEFAULT_ITEM_PATH {
        bus_name.to_owned()
    } else {
        format!("{bus_name}{object_path}")
    }
}

// --- Host role: track items registered with whichever watcher is active ---

struct ItemEntry {
    item: TrayItem,
    _properties_sub: gio::SignalSubscription,
    _new_signals_sub: gio::SignalSubscription,
}

struct WatcherLink {
    owner: String,
    _registered_sub: gio::SignalSubscription,
    _unregistered_sub: gio::SignalSubscription,
}

struct HostRegistry {
    connection: gio::DBusConnection,
    events: Sender<Vec<TrayItem>>,
    items: RefCell<HashMap<String, ItemEntry>>,
    item_watches: RefCell<HashMap<String, gio::SignalSubscription>>,
    watcher_link: RefCell<Option<WatcherLink>>,
    cancellation: gio::Cancellable,
    local_watcher: Rc<WatcherRegistry>,
}

impl HostRegistry {
    fn new(
        connection: gio::DBusConnection,
        events: Sender<Vec<TrayItem>>,
        cancellation: gio::Cancellable,
        local_watcher: Rc<WatcherRegistry>,
    ) -> Self {
        Self {
            connection,
            events,
            items: RefCell::new(HashMap::new()),
            item_watches: RefCell::new(HashMap::new()),
            watcher_link: RefCell::new(None),
            cancellation,
            local_watcher,
        }
    }

    fn publish_snapshot(&self) {
        let mut items: Vec<TrayItem> = self
            .items
            .borrow()
            .values()
            .map(|entry| entry.item.clone())
            .collect();
        items.sort_by(|a, b| a.key.cmp(&b.key));
        let _ = self.events.try_send(items);
    }

    fn add_item(self: &Rc<Self>, service: String) {
        if self.cancellation.is_cancelled() {
            return;
        }
        if self.items.borrow().contains_key(&service) {
            return;
        }
        let (bus_name, object_path) = split_service(&service, None);
        if !gio::dbus_is_name(&bus_name) || !glib::Variant::is_object_path(&object_path) {
            return;
        }
        // Track the registration even if its owner changes during the first GetAll.
        self.item_watches
            .borrow_mut()
            .entry(service.clone())
            .or_insert_with(|| {
                let host = self.clone();
                watch_owner_loss(&self.connection, &bus_name, move |_, name, old, new| {
                    host.item_owner_lost(name, old, new);
                })
            });
        let Some(owner) = current_name_owner(&self.connection, &bus_name, &self.cancellation)
        else {
            return;
        };
        let Some(mut item) =
            fetch_tray_item(&self.connection, &owner, &object_path, &self.cancellation)
        else {
            return;
        };
        item.key = format!("{bus_name}{object_path}");

        let prop_host = self.clone();
        let prop_service = service.clone();
        let properties_sub = self.connection.subscribe_to_signal(
            Some(&owner),
            Some(PROPERTIES_INTERFACE),
            Some("PropertiesChanged"),
            Some(&object_path),
            None,
            gio::DBusSignalFlags::NONE,
            move |_signal| prop_host.refresh_item(&prop_service, false),
        );

        // Some items still predate reliable `PropertiesChanged` support and
        // instead emit one of the `New*` signals directly; a full refetch on
        // any of them is cheap enough given how few items there usually are.
        let new_host = self.clone();
        let new_service = service.clone();
        let new_signals_sub = self.connection.subscribe_to_signal(
            Some(&owner),
            None,
            None,
            Some(&object_path),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                if matches!(
                    signal.interface_name,
                    ITEM_INTERFACE | ITEM_INTERFACE_FALLBACK
                ) && signal.signal_name.starts_with("New")
                {
                    let new_pixels = matches!(signal.signal_name, "NewIcon" | "NewAttentionIcon");
                    new_host.refresh_item(&new_service, new_pixels);
                }
            },
        );

        // Never publish properties fetched from an owner that lost the name.
        if current_name_owner(&self.connection, &bus_name, &self.cancellation).as_ref()
            != Some(&owner)
        {
            return;
        }

        // Icon caches outlive an item: one that registers again must not find its old pictures.
        static REGISTERED: AtomicU64 = AtomicU64::new(0);
        item.icon_revision = REGISTERED.fetch_add(1, Ordering::Relaxed) << 32;
        self.items.borrow_mut().insert(
            service,
            ItemEntry {
                item,
                _properties_sub: properties_sub,
                _new_signals_sub: new_signals_sub,
            },
        );
        self.publish_snapshot();
    }

    fn refresh_item(self: &Rc<Self>, service: &str, new_pixels: bool) {
        if self.cancellation.is_cancelled() {
            return;
        }
        let Some((bus_name, object_path)) = self
            .items
            .borrow()
            .get(service)
            .map(|entry| (entry.item.service.clone(), entry.item.object_path.clone()))
        else {
            return;
        };
        let refreshed = fetch_tray_item(
            &self.connection,
            &bus_name,
            &object_path,
            &self.cancellation,
        );
        if let Some(entry) = self.items.borrow_mut().get_mut(service) {
            let revision = entry.item.icon_revision.wrapping_add(u64::from(new_pixels));
            if let Some(mut item) = refreshed {
                item.key.clone_from(&entry.item.key);
                entry.item = item;
            } else if !new_pixels {
                return;
            }
            // On a transient GetAll failure the last known path is still usable.
            entry.item.icon_revision = revision;
        }
        self.publish_snapshot();
    }

    fn remove_items(&self, services: &[String]) {
        let before = self.items.borrow().len();
        for service in services {
            self.item_watches.borrow_mut().remove(service);
            self.items.borrow_mut().remove(service);
        }
        if self.items.borrow().len() != before {
            self.publish_snapshot();
        }
    }

    fn item_owner_lost(self: &Rc<Self>, name: &str, old: &str, new: &str) {
        // Retire every path on this name before waiting for the external watcher.
        // A queued loss may predate an item we already fetched from a newer owner.
        let items = self.items.borrow();
        let retired: Vec<_> = self
            .item_watches
            .borrow()
            .keys()
            .filter(|service| {
                service.split('/').next() == Some(name)
                    && items
                        .get(*service)
                        .is_none_or(|entry| entry.item.service == old)
            })
            .cloned()
            .collect();
        drop(items);
        if retired.is_empty() {
            return;
        }
        self.remove_items(&retired);
        if new.is_empty() || self.cancellation.is_cancelled() {
            return;
        }
        let link = self.watcher_link.borrow();
        if let Some(watcher) = link.as_ref()
            && self.connection.unique_name().as_deref() != Some(watcher.owner.as_str())
        {
            for service in self.external_items(&watcher.owner) {
                if service.split('/').next() == Some(name) {
                    self.add_item(service);
                }
            }
        }
    }

    fn external_items(&self, watcher: &str) -> Vec<String> {
        self.connection
            .call_sync(
                Some(watcher),
                WATCHER_OBJECT_PATH,
                PROPERTIES_INTERFACE,
                "Get",
                Some(&(WATCHER_INTERFACE, "RegisteredStatusNotifierItems").to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                2_000,
                Some(&self.cancellation),
            )
            .ok()
            .and_then(|reply| reply.get::<(glib::Variant,)>())
            .and_then(|(value,)| value.get::<Vec<String>>())
            .unwrap_or_default()
    }

    fn clear(self: &Rc<Self>) {
        let had_items = !self.items.borrow().is_empty();
        self.items.borrow_mut().clear();
        self.item_watches.borrow_mut().clear();
        *self.watcher_link.borrow_mut() = None;
        if had_items {
            self.publish_snapshot();
        }
    }
}

fn watch_watcher(host: Rc<HostRegistry>) -> gio::SignalSubscription {
    let signal_host = host.clone();
    let subscription = host.connection.subscribe_to_signal(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        Some("/org/freedesktop/DBus"),
        Some(WATCHER_BUS_NAME),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((_, _, new_owner)) = signal.parameters.get::<(String, String, String)>()
            else {
                return;
            };
            if new_owner.is_empty() {
                signal_host.clear();
            } else {
                on_watcher_appeared(signal.connection, &new_owner, &signal_host);
            }
        },
    );
    // `NameOwnerChanged` only reports future transitions; check whether the
    // watcher (possibly our own, just requested a moment ago via
    // `bus_own_name_on_connection`, or another process') already owns the
    // name right now, since we'd otherwise miss an acquisition that landed
    // before this subscription was in place.
    if let Some(owner) = current_name_owner(&host.connection, WATCHER_BUS_NAME, &host.cancellation)
    {
        on_watcher_appeared(&host.connection, &owner, &host);
    }
    subscription
}

fn on_watcher_appeared(
    connection: &gio::DBusConnection,
    name_owner: &str,
    host: &Rc<HostRegistry>,
) {
    if host.cancellation.is_cancelled() {
        return;
    }
    if host
        .watcher_link
        .borrow()
        .as_ref()
        .is_some_and(|link| link.owner == name_owner)
    {
        return;
    }
    host.clear();
    let host_id = connection
        .unique_name()
        .map_or_else(String::new, |name| name.to_string());
    let local = connection
        .unique_name()
        .is_some_and(|name| name.as_str() == name_owner);
    if local {
        // Calling our own object synchronously prevents this same main
        // context from dispatching the reply. Use the local registry instead.
        host.local_watcher
            .hosts
            .set(host.local_watcher.hosts.get().saturating_add(1));
        let _ = connection.emit_signal(
            None,
            WATCHER_OBJECT_PATH,
            WATCHER_INTERFACE,
            "StatusNotifierHostRegistered",
            None,
        );
    } else {
        let _ = connection.call_sync(
            Some(name_owner),
            WATCHER_OBJECT_PATH,
            WATCHER_INTERFACE,
            "RegisterStatusNotifierHost",
            Some(&(host_id,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2_000,
            Some(&host.cancellation),
        );
    }

    let registered_host = host.clone();
    let registered_sub = connection.subscribe_to_signal(
        Some(name_owner),
        Some(WATCHER_INTERFACE),
        Some("StatusNotifierItemRegistered"),
        Some(WATCHER_OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((service,)) = signal.parameters.get::<(String,)>() {
                registered_host.add_item(service);
            }
        },
    );
    let unregistered_host = host.clone();
    let unregistered_sub = connection.subscribe_to_signal(
        Some(name_owner),
        Some(WATCHER_INTERFACE),
        Some("StatusNotifierItemUnregistered"),
        Some(WATCHER_OBJECT_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            if let Some((service,)) = signal.parameters.get::<(String,)>() {
                unregistered_host.remove_items(&[service]);
            }
        },
    );
    *host.watcher_link.borrow_mut() = Some(WatcherLink {
        owner: name_owner.to_owned(),
        _registered_sub: registered_sub,
        _unregistered_sub: unregistered_sub,
    });

    let existing = if local {
        host.local_watcher.items.borrow().clone()
    } else {
        host.external_items(name_owner)
    };
    for service in existing {
        host.add_item(service);
    }
}

fn fetch_tray_item(
    connection: &gio::DBusConnection,
    bus_name: &str,
    object_path: &str,
    cancellation: &gio::Cancellable,
) -> Option<TrayItem> {
    let properties = fetch_properties(
        connection,
        bus_name,
        object_path,
        ITEM_INTERFACE,
        cancellation,
    )
    .or_else(|| {
        fetch_properties(
            connection,
            bus_name,
            object_path,
            ITEM_INTERFACE_FALLBACK,
            cancellation,
        )
    })?;
    Some(build_tray_item(bus_name, object_path, &properties))
}

fn fetch_properties(
    connection: &gio::DBusConnection,
    bus_name: &str,
    object_path: &str,
    interface: &str,
    cancellation: &gio::Cancellable,
) -> Option<HashMap<String, glib::Variant>> {
    let reply = connection
        .call_sync(
            Some(bus_name),
            object_path,
            PROPERTIES_INTERFACE,
            "GetAll",
            Some(&(interface,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            1_500,
            Some(cancellation),
        )
        .ok()?;
    let (properties,) = reply.get::<(HashMap<String, glib::Variant>,)>()?;
    (!properties.is_empty()).then_some(properties)
}

fn build_tray_item(
    bus_name: &str,
    object_path: &str,
    properties: &HashMap<String, glib::Variant>,
) -> TrayItem {
    let id = properties
        .get("Id")
        .and_then(|value| value.get::<String>())
        .unwrap_or_default();
    let title = properties
        .get("Title")
        .and_then(|value| value.get::<String>())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| id.clone());
    let status = properties
        .get("Status")
        .and_then(|value| value.get::<String>())
        .map_or(TrayStatus::Passive, |status| match status.as_str() {
            "Active" => TrayStatus::Active,
            "NeedsAttention" => TrayStatus::NeedsAttention,
            _ => TrayStatus::Passive,
        });
    let attention = if status == TrayStatus::NeedsAttention {
        icon_from_properties(properties, "AttentionIconName", "AttentionIconPixmap")
    } else {
        TrayIcon::None
    };
    let normal = icon_from_properties(properties, "IconName", "IconPixmap");
    let (icon, normal_icon) = if attention == TrayIcon::None {
        (normal, None)
    } else {
        (attention, (normal != TrayIcon::None).then_some(normal))
    };
    let tooltip = tooltip_from_properties(properties)
        .or_else(|| Some(title.clone()).filter(|title| !title.is_empty()));
    let item_is_menu = properties
        .get("ItemIsMenu")
        .and_then(|value| value.get::<bool>())
        .unwrap_or(false);
    let menu_path = properties
        .get("Menu")
        .and_then(|value| value.get::<glib::variant::ObjectPath>())
        .map(|path| path.to_string())
        .filter(|path| path != "/" && !path.is_empty());

    TrayItem {
        key: format!("{bus_name}{object_path}"),
        service: bus_name.to_owned(),
        object_path: object_path.to_owned(),
        id,
        title,
        tooltip,
        icon,
        normal_icon,
        icon_revision: 0,
        status,
        item_is_menu,
        menu_path,
    }
}

fn icon_from_properties(
    properties: &HashMap<String, glib::Variant>,
    name_key: &str,
    pixmap_key: &str,
) -> TrayIcon {
    let name = properties
        .get(name_key)
        .and_then(glib::Variant::str)
        .filter(|s| s.len() < libc::PATH_MAX as usize)
        .unwrap_or_default()
        .to_owned();
    let theme_path = properties
        .get("IconThemePath")
        .and_then(glib::Variant::str)
        .filter(|s| s.len() < libc::PATH_MAX as usize)
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute());
    let mut remaining_bytes = 8 * 1024 * 1024;
    let mut pixmaps: Vec<TrayPixmap> = properties
        .get(pixmap_key)
        .filter(|v| v.is::<Vec<(i32, i32, Vec<u8>)>>())
        .into_iter()
        .flat_map(|v| v.iter().take(32))
        .filter_map(|variant| {
            let width = variant.child_get(0);
            let height = variant.child_get(1);
            let data = variant.child_value(2);
            let len = data.size();
            if !valid_pixmap(width, height, len) || len > remaining_bytes {
                return None;
            }
            remaining_bytes -= len;
            Some(TrayPixmap {
                width,
                height,
                argb: data.fixed_array::<u8>().ok()?.into(),
            })
        })
        .collect();
    if name.is_empty() {
        if pixmaps.is_empty() {
            return TrayIcon::None;
        }
        if pixmaps.len() == 1 {
            let TrayPixmap {
                width,
                height,
                argb,
            } = pixmaps.pop().unwrap();
            return TrayIcon::Pixmap {
                width,
                height,
                argb,
            };
        }
    } else if theme_path.is_none() && pixmaps.is_empty() {
        return TrayIcon::Name(name);
    }
    TrayIcon::Sources {
        name,
        theme_path,
        pixmaps,
    }
}

pub(crate) fn valid_pixmap(width: i32, height: i32, byte_len: usize) -> bool {
    (1..=1024).contains(&width)
        && (1..=1024).contains(&height)
        && byte_len == (width * height * 4) as usize
}

/// The freedesktop tooltip struct is `(icon-name, icon-pixmap, title, text)`;
/// only the text (falling back to the title) is used here, since the icon
/// shown is always the item's own icon rather than the tooltip's.
fn tooltip_from_properties(properties: &HashMap<String, glib::Variant>) -> Option<String> {
    let tooltip = properties
        .get("ToolTip")
        .filter(|v| v.is::<(String, Vec<(i32, i32, Vec<u8>)>, String, String)>())?;
    [3, 2].into_iter().find_map(|index| {
        let field = tooltip.child_value(index);
        field.str().filter(|s| !s.is_empty()).map(str::to_owned)
    })
}

// --- User-initiated actions: fresh short-lived connections, mirroring `media::control` ---

fn call_item(
    service: &str,
    object_path: &str,
    method: &str,
    params: Option<&glib::Variant>,
) -> Result<()> {
    call_item_if(service, object_path, method, params, &|| true)
}

pub(crate) fn call_item_if(
    service: &str,
    object_path: &str,
    method: &str,
    params: Option<&glib::Variant>,
    allowed: &dyn Fn() -> bool,
) -> Result<()> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    let call = |interface| {
        if !allowed() {
            return Ok(None);
        }
        connection
            .call_sync(
                Some(service),
                object_path,
                interface,
                method,
                params,
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                1_500,
                None::<&gio::Cancellable>,
            )
            .map(Some)
    };
    call(ITEM_INTERFACE)
        .or_else(|error| {
            if error.matches(gio::DBusError::UnknownMethod)
                || error.matches(gio::DBusError::UnknownInterface)
            {
                call(ITEM_INTERFACE_FALLBACK)
            } else {
                Err(error)
            }
        })
        .with_context(|| format!("{method} failed for {service}{object_path}"))?;
    Ok(())
}

/// Primary (left) click.
pub fn activate(service: &str, object_path: &str, x: i32, y: i32) -> Result<()> {
    call_item(service, object_path, "Activate", Some(&(x, y).to_variant()))
}

/// Middle click, per the spec "a secondary and less important form of activation".
pub fn secondary_activate(service: &str, object_path: &str, x: i32, y: i32) -> Result<()> {
    call_item(
        service,
        object_path,
        "SecondaryActivate",
        Some(&(x, y).to_variant()),
    )
}

/// Right click fallback for items that did not advertise a `Menu` object.
pub fn context_menu(service: &str, object_path: &str, x: i32, y: i32) -> Result<()> {
    call_item(
        service,
        object_path,
        "ContextMenu",
        Some(&(x, y).to_variant()),
    )
}

pub fn scroll(service: &str, object_path: &str, delta: i32, horizontal: bool) -> Result<()> {
    call_item(
        service,
        object_path,
        "Scroll",
        Some(&scroll_params(delta, horizontal)),
    )
}

pub(crate) fn scroll_params(delta: i32, horizontal: bool) -> glib::Variant {
    (delta, if horizontal { "horizontal" } else { "vertical" }).to_variant()
}

/// Fetches and parses a `com.canonical.dbusmenu` layout, for a right click
/// on an item that advertised a `Menu` object path.
pub fn menu_layout(service: &str, menu_path: &str) -> Result<TrayMenuItem> {
    submenu_layout(service, menu_path, 0, &|| true)
}

pub(crate) fn submenu_layout(
    service: &str,
    menu_path: &str,
    parent: i32,
    allowed: &dyn Fn() -> bool,
) -> Result<TrayMenuItem> {
    anyhow::ensure!(allowed(), "tray menu request cancelled");
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    anyhow::ensure!(allowed(), "tray menu request cancelled");
    // Some clients populate their menu lazily and expect `AboutToShow` on
    // the root before `GetLayout` reflects it; best-effort per spec, so
    // failures here are not fatal to fetching whatever layout exists.
    let _ = connection.call_sync(
        Some(service),
        menu_path,
        MENU_INTERFACE,
        "AboutToShow",
        Some(&(parent,).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        1_000,
        None::<&gio::Cancellable>,
    );
    anyhow::ensure!(allowed(), "tray menu request cancelled");
    read_layout(&connection, service, menu_path, parent, -1)
}

/// The whole menu as the application has it now, without asking it to prepare any part.
pub(crate) fn menu_tree(service: &str, menu_path: &str) -> Result<TrayMenuItem> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    read_layout(&connection, service, menu_path, 0, -1)
}

/// Gets a message when the menu's rows change, until it is dropped. Changes that come before the
/// last one was read are one message.
pub(crate) fn watch_menu(service: &str, menu_path: &str) -> async_channel::Receiver<()> {
    let (changed, changes) = async_channel::bounded(1);
    let (service, menu_path) = (service.to_owned(), menu_path.to_owned());
    // A subscription reports to the main context of the thread that made it.
    thread::spawn(move || {
        let context = glib::MainContext::new();
        let watched = context.with_thread_default(|| -> Result<(), glib::Error> {
            let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)?;
            let sender = changed.clone();
            let _updates = connection.subscribe_to_signal(
                Some(&service),
                Some(MENU_INTERFACE),
                None,
                Some(&menu_path),
                None,
                gio::DBusSignalFlags::NONE,
                move |signal| {
                    if matches!(
                        signal.signal_name,
                        "LayoutUpdated" | "ItemsPropertiesUpdated"
                    ) {
                        let _ = sender.try_send(());
                    }
                },
            );
            context.block_on(changed.closed());
            Ok(())
        });
        if !matches!(watched, Ok(Ok(()))) {
            warn!("cannot watch the menu of {service}: {watched:?}");
        }
    });
    changes
}

pub(crate) fn current_menu_row(
    service: &str,
    path: &str,
    entry: &TrayMenuItem,
    allowed: &dyn Fn() -> bool,
) -> bool {
    if !allowed() {
        return false;
    }
    let Ok(connection) = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>) else {
        return false;
    };
    // A menu server can remove, disable, or reuse a row id while it is open.
    allowed() && read_layout(&connection, service, path, entry.id, 0).is_ok_and(|row| row == *entry)
}

fn read_layout(
    connection: &gio::DBusConnection,
    service: &str,
    menu_path: &str,
    parent: i32,
    depth: i32,
) -> Result<TrayMenuItem> {
    let reply = connection
        .call_sync(
            Some(service),
            menu_path,
            MENU_INTERFACE,
            "GetLayout",
            Some(&(parent, depth, Vec::<String>::new()).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            2_000,
            None::<&gio::Cancellable>,
        )
        .context("GetLayout failed")?;
    let (_revision, root) = reply
        .get::<(u32, RawMenuNode)>()
        .context("malformed DBusMenu layout")?;
    Ok(menu_item_from_raw(&root))
}

/// Sends a `com.canonical.dbusmenu` `Event` call for `event_id` (typically
/// `"clicked"`) on menu entry `id`.
pub fn menu_event(service: &str, menu_path: &str, id: i32, event_id: &str) -> Result<()> {
    menu_event_if(service, menu_path, id, event_id, &|| true)
}

pub(crate) fn menu_event_if(
    service: &str,
    menu_path: &str,
    id: i32,
    event_id: &str,
    allowed: &dyn Fn() -> bool,
) -> Result<()> {
    let connection = gio::bus_get_sync(gio::BusType::Session, None::<&gio::Cancellable>)
        .context("failed to connect to the session D-Bus")?;
    if !allowed() {
        return Ok(());
    }
    connection
        .call_sync(
            Some(service),
            menu_path,
            MENU_INTERFACE,
            "Event",
            Some(&(id, event_id, "".to_variant(), 0u32).to_variant()),
            None,
            gio::DBusCallFlags::NO_AUTO_START,
            1_000,
            None::<&gio::Cancellable>,
        )
        .context("Event failed")?;
    Ok(())
}

/// `(id, properties, children)`, where `children` is an array of variants
/// each wrapping another node of this same shape -- DBusMenu's recursive
/// `(ia{sv}av)` layout type.
type RawMenuNode = (i32, HashMap<String, glib::Variant>, Vec<glib::Variant>);

/// `icon-data` is a PNG. Its size is the application's to choose, so decode it with limits.
fn menu_icon(properties: &HashMap<String, glib::Variant>) -> TrayIcon {
    let name = properties
        .get("icon-name")
        .and_then(glib::Variant::str)
        .filter(|name| name.len() < libc::PATH_MAX as usize)
        .unwrap_or_default()
        .to_owned();
    let decode = |png: &[u8]| {
        let mut reader = image::ImageReader::with_format(Cursor::new(png), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(1024);
        limits.max_image_height = Some(1024);
        reader.limits(limits);
        let mut image = reader.decode().ok()?.into_rgba8();
        for pixel in image.pixels_mut() {
            pixel.0.rotate_right(1);
        }
        Some(TrayPixmap {
            width: image.width() as i32,
            height: image.height() as i32,
            argb: image.into_raw().into(),
        })
    };
    let pixmaps: Vec<_> = properties
        .get("icon-data")
        .and_then(|data| data.fixed_array::<u8>().ok())
        .and_then(decode)
        .into_iter()
        .collect();
    if name.is_empty() && pixmaps.is_empty() {
        return TrayIcon::None;
    }
    TrayIcon::Sources {
        name,
        theme_path: None,
        pixmaps,
    }
}

fn menu_item_from_raw(node: &RawMenuNode) -> TrayMenuItem {
    let (id, properties, children) = node;
    let separator = properties
        .get("type")
        .and_then(|value| value.get::<String>())
        .as_deref()
        == Some("separator");
    let label = properties
        .get("label")
        .and_then(|value| value.get::<String>())
        .map(|label| strip_mnemonic(&label))
        .unwrap_or_default();
    let enabled = properties
        .get("enabled")
        .and_then(|value| value.get::<bool>())
        .unwrap_or(true);
    let visible = properties
        .get("visible")
        .and_then(|value| value.get::<bool>())
        .unwrap_or(true);
    let toggle = properties
        .get("toggle-type")
        .and_then(|v| v.str())
        .filter(|kind| matches!(*kind, "checkmark" | "radio"))
        .map(|kind| TrayToggle {
            radio: kind == "radio",
            checked: match properties.get("toggle-state").and_then(|v| v.get::<i32>()) {
                Some(1) => Some(true),
                Some(0) => Some(false),
                _ => None,
            },
        });
    let children: Vec<_> = children
        .iter()
        .filter_map(|child| child.get::<RawMenuNode>())
        .map(|child| menu_item_from_raw(&child))
        .collect();
    TrayMenuItem {
        id: *id,
        label,
        enabled,
        visible,
        separator,
        icon: menu_icon(properties),
        toggle,
        submenu: !children.is_empty()
            || properties.get("children-display").and_then(|v| v.str()) == Some("submenu"),
        children,
    }
}

/// Strips single `_` mnemonic markers from a DBusMenu label (GTK/Qt
/// convention), keeping a literal underscore where the source doubled it.
fn strip_mnemonic(label: &str) -> String {
    let mut result = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '_' {
            if chars.peek() == Some(&'_') {
                result.push('_');
                chars.next();
            }
            continue;
        }
        result.push(character);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read},
        process::{Child, Command, Stdio},
        sync::mpsc,
        time::{Duration, Instant},
    };

    const TEST_TIMEOUT: Duration = Duration::from_secs(3);

    #[test]
    fn disable_cancels_stalled_private_socket_auth_without_joining() {
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixListener},
        };
        let name = format!("mithshell-tray-stalled-auth-{}", std::process::id());
        let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let socket = UnixListener::bind_addr(&address).unwrap();
        let (accepted, accept) = mpsc::channel();
        let (closed, close) = mpsc::channel();
        let peer = thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            stream.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
            accepted.send(()).unwrap();
            // Deliberately never answer the D-Bus AUTH handshake.
            let mut bytes = [0; 256];
            loop {
                if stream.read(&mut bytes).unwrap() == 0 {
                    break;
                }
            }
            closed.send(()).unwrap();
        });
        let (result, results) = mpsc::channel();
        let mut listener = Listener::spawn(move |cancellation, stopped| {
            let context = glib::MainContext::new();
            let (sender, _) = async_channel::unbounded();
            let error = context
                .with_thread_default(|| {
                    run_at_address(
                        &context,
                        sender,
                        stopped,
                        &cancellation,
                        &format!("unix:abstract={name}"),
                        |_, _, _| {},
                    )
                })
                .unwrap()
                .unwrap_err();
            result.send(error.to_string()).unwrap();
        });
        accept.recv_timeout(TEST_TIMEOUT).unwrap();
        let finished = listener.finished.take().unwrap();
        let start = Instant::now();
        drop(listener);
        assert!(
            start.elapsed() < Duration::from_millis(250),
            "disable must not join authentication"
        );
        finished
            .recv_timeout(TEST_TIMEOUT)
            .expect("authentication must observe cancellation");
        assert!(
            results
                .recv_timeout(TEST_TIMEOUT)
                .unwrap()
                .contains("failed to connect")
        );
        close
            .recv_timeout(TEST_TIMEOUT)
            .expect("canceled authentication must close its private transport");
        peer.join().unwrap();
    }

    #[test]
    fn replacement_waits_for_cleanup_and_canceled_queued_workers_never_start() {
        let (ready, started) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let mut first = Listener::spawn(move |_, stopped| {
            ready.send(()).unwrap();
            stopped.recv_blocking().unwrap();
            // Model a teardown that cannot finish yet, after cancel arrived.
            released.recv_timeout(TEST_TIMEOUT).unwrap();
        });
        started.recv_timeout(TEST_TIMEOUT).unwrap();
        let first_done = first.finished.take().unwrap();
        let start = Instant::now();
        drop(first);
        assert!(start.elapsed() < Duration::from_millis(250));
        let (unexpected, unexpected_start) = mpsc::channel();
        let mut queued = Listener::spawn(move |_, _| {
            unexpected.send(()).unwrap();
        });
        let queued_done = queued.finished.take().unwrap();
        drop(queued);
        queued_done
            .recv_timeout(TEST_TIMEOUT)
            .expect("canceled queued worker must finish even while old cleanup is stalled");
        let (latest, latest_start) = mpsc::channel();
        let mut last = Listener::spawn(move |_, stopped| {
            latest.send(()).unwrap();
            stopped.recv_blocking().unwrap();
        });
        assert!(
            latest_start.try_recv().is_err(),
            "replacement cannot own resources before old cleanup"
        );
        release.send(()).unwrap();
        first_done.recv_timeout(TEST_TIMEOUT).unwrap();
        latest_start.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(
            unexpected_start.recv_timeout(TEST_TIMEOUT).is_err(),
            "canceled queued worker must not connect"
        );
        let last_done = last.finished.take().unwrap();
        drop(last);
        last_done.recv_timeout(TEST_TIMEOUT).unwrap();
    }

    #[test]
    fn private_bus_disable_releases_ownership_and_cancels_stalled_watcher_calls() {
        struct PrivateBus(Child);
        impl Drop for PrivateBus {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut bus = PrivateBus(
            Command::new("dbus-daemon")
                .arg(concat!(
                    "--config-file=",
                    env!("CARGO_MANIFEST_DIR"),
                    "/scripts/test-session-bus.conf"
                ))
                .args(["--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("private dbus-daemon must be installed"),
        );
        let mut address = String::new();
        BufReader::new(bus.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_owned();
        let observer = gio::DBusConnection::for_address_sync(
            &address,
            gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
            None::<&gio::DBusAuthObserver>,
            None::<&gio::Cancellable>,
        )
        .unwrap();
        let (ready, acquired) = mpsc::channel();
        let listener_address = address.clone();
        let mut listener = Listener::spawn(move |cancellation, stopped| {
            let context = glib::MainContext::new();
            let (sender, _) = async_channel::unbounded();
            let registries = Rc::new(RefCell::new(None));
            let captured_registries = registries.clone();
            let callback_capture = Rc::new(());
            let callback_weak = Rc::downgrade(&callback_capture);
            context
                .with_thread_default(|| {
                    run_at_address(
                        &context,
                        sender,
                        stopped,
                        &cancellation,
                        &listener_address,
                        move |connection, host, watcher| {
                            let _keep_capture_alive = &callback_capture;
                            *captured_registries.borrow_mut() =
                                Some((Rc::downgrade(host), Rc::downgrade(watcher)));
                            ready
                                .send(connection.unique_name().unwrap().to_string())
                                .unwrap();
                        },
                    )
                })
                .unwrap()
                .unwrap();
            // Assert while the private MainContext is STILL ALIVE. Merely
            // dropping it here would hide leaked queued callback captures.
            assert!(
                callback_weak.upgrade().is_none(),
                "name-owner callback capture must be destroyed by cleanup"
            );
            let (host, watcher) = registries.borrow_mut().take().unwrap();
            assert!(
                host.upgrade().is_none(),
                "all signal subscription captures must release HostRegistry"
            );
            assert!(
                watcher.upgrade().is_none(),
                "registered object and subscription captures must release WatcherRegistry"
            );
        });
        // Local watcher registration must not spend two sync-call timeouts
        // waiting for replies that this very context would have to dispatch.
        let listener_owner = acquired
            .recv_timeout(TEST_TIMEOUT)
            .expect("self watcher registration must be immediate");
        let has_owner = |name: &str| {
            observer
                .call_sync(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "NameHasOwner",
                    Some(&(name,).to_variant()),
                    None,
                    gio::DBusCallFlags::NONE,
                    1_000,
                    None::<&gio::Cancellable>,
                )
                .unwrap()
                .get::<(bool,)>()
                .unwrap()
                .0
        };
        assert!(has_owner(WATCHER_BUS_NAME));
        let finished = listener.finished.take().unwrap();
        let start = Instant::now();
        drop(listener);
        assert!(start.elapsed() < Duration::from_millis(250));
        finished
            .recv_timeout(TEST_TIMEOUT)
            .expect("private watcher teardown must finish");
        let deadline = Instant::now() + TEST_TIMEOUT;
        while has_owner(WATCHER_BUS_NAME) || has_owner(&listener_owner) {
            assert!(
                Instant::now() < deadline,
                "both watcher and unique names must vanish: the bus must drop the connection and all its match rules"
            );
            thread::sleep(Duration::from_millis(1));
        }
        // Now an external watcher deliberately retains the invocation without
        // replying. Cancellation must interrupt this setup-time sync call too.
        let service = observer.clone();
        let (service_ready, service_started) = mpsc::channel();
        let (called, calls) = mpsc::channel();
        let (stop_service, service_stopped) = async_channel::bounded(1);
        let server = thread::spawn(move || {
            let context = glib::MainContext::new();
            context
                .with_thread_default(|| {
                    let info = gio::DBusNodeInfo::for_xml(WATCHER_INTROSPECTION_XML).unwrap();
                    let invocations = Rc::new(RefCell::new(Vec::new()));
                    let pending = invocations.clone();
                    let registration = service
                        .register_object(
                            WATCHER_OBJECT_PATH,
                            &info.lookup_interface(WATCHER_INTERFACE).unwrap(),
                        )
                        .method_call(move |_, _, _, _, _, _, invocation| {
                            pending.borrow_mut().push(invocation);
                            called.send(()).unwrap();
                        })
                        .build()
                        .unwrap();
                    service
                        .call_sync(
                            Some("org.freedesktop.DBus"),
                            "/org/freedesktop/DBus",
                            "org.freedesktop.DBus",
                            "RequestName",
                            Some(&(WATCHER_BUS_NAME, 0u32).to_variant()),
                            None,
                            gio::DBusCallFlags::NONE,
                            1_000,
                            None::<&gio::Cancellable>,
                        )
                        .unwrap();
                    let main_loop = glib::MainLoop::new(Some(&context), false);
                    let stop_loop = main_loop.clone();
                    context.spawn_local(async move {
                        let _ = service_stopped.recv().await;
                        stop_loop.quit();
                    });
                    service_ready.send(()).unwrap();
                    main_loop.run();
                    invocations.borrow_mut().clear();
                    service.unregister_object(registration).unwrap();
                })
                .unwrap();
        });
        service_started.recv_timeout(TEST_TIMEOUT).unwrap();
        let mut listener = Listener::spawn(move |cancellation, stopped| {
            let context = glib::MainContext::new();
            let (sender, _) = async_channel::unbounded();
            context
                .with_thread_default(|| {
                    run_at_address(
                        &context,
                        sender,
                        stopped,
                        &cancellation,
                        &address,
                        |_, _, _| {},
                    )
                })
                .unwrap()
                .unwrap();
        });
        calls
            .recv_timeout(TEST_TIMEOUT)
            .expect("external watcher must receive the deliberately stalled call");
        let finished = listener.finished.take().unwrap();
        let start = Instant::now();
        drop(listener);
        assert!(start.elapsed() < Duration::from_millis(250));
        finished.recv_timeout(Duration::from_secs(1)).expect(
            "cancel must interrupt a pending synchronous watcher call before its 2-second timeout",
        );
        assert!(
            has_owner(WATCHER_BUS_NAME),
            "cancel must not release the external watcher's name"
        );
        stop_service.send_blocking(()).unwrap();
        server.join().unwrap();
        observer.close_sync(None::<&gio::Cancellable>).unwrap();
    }

    #[test]
    fn splits_a_bare_bus_name() {
        assert_eq!(
            split_service("org.foo.Bar", None),
            ("org.foo.Bar".to_owned(), DEFAULT_ITEM_PATH.to_owned())
        );
    }

    #[test]
    fn splits_a_compound_service_with_a_custom_path() {
        assert_eq!(
            split_service("org.foo.Bar/org/ayatana/NotificationItem/Item1", None),
            (
                "org.foo.Bar".to_owned(),
                "/org/ayatana/NotificationItem/Item1".to_owned()
            )
        );
    }

    #[test]
    fn splits_a_bare_path_using_the_sender_as_the_bus_name() {
        assert_eq!(
            split_service("/StatusNotifierItem", Some(":1.42")),
            (":1.42".to_owned(), "/StatusNotifierItem".to_owned())
        );
    }

    /// Regression test for a real-world bug: ayatana/appindicator-based
    /// items (Spotify, Steam, nm-applet, blueman, ...) call
    /// `RegisterStatusNotifierItem` with a bare, non-default object path
    /// like `/org/ayatana/NotificationItem/spotify_client`, expecting the
    /// watcher to remember the caller's bus name for them. Without
    /// normalizing before storing, `RegisteredStatusNotifierItems` and the
    /// registration signal would carry an unresolvable bare path once the
    /// original `sender` is out of scope, and every host (including our
    /// own) would silently fail to add the item.
    #[test]
    fn normalizes_and_round_trips_an_ayatana_style_bare_path_registration() {
        let (bus_name, object_path) = split_service(
            "/org/ayatana/NotificationItem/spotify_client",
            Some(":1.99"),
        );
        assert_eq!(bus_name, ":1.99");
        assert_eq!(object_path, "/org/ayatana/NotificationItem/spotify_client");

        let normalized = normalize_service(&bus_name, &object_path);
        assert_eq!(
            normalized,
            ":1.99/org/ayatana/NotificationItem/spotify_client"
        );

        // Resolvable again with no `sender` at all, exactly like a host
        // that only ever sees the normalized string.
        assert_eq!(split_service(&normalized, None), (bus_name, object_path));
    }

    #[test]
    fn normalize_collapses_the_default_path_to_a_bare_bus_name() {
        assert_eq!(
            normalize_service("org.foo.Bar", DEFAULT_ITEM_PATH),
            "org.foo.Bar"
        );
    }

    #[test]
    fn strips_single_underscore_mnemonics_but_keeps_doubled_ones() {
        assert_eq!(strip_mnemonic("_Quit"), "Quit");
        assert_eq!(strip_mnemonic("Save __As__"), "Save _As_");
        assert_eq!(strip_mnemonic("No mnemonic"), "No mnemonic");
    }

    #[test]
    fn retains_name_and_sized_pixmap_fallbacks_while_ignoring_malformed_sizes() {
        let properties = HashMap::from([
            ("IconName".to_owned(), "app-icon".to_variant()),
            (
                "IconThemePath".to_owned(),
                "/opt/example/icons".to_variant(),
            ),
            (
                "IconPixmap".to_owned(),
                vec![
                    (i32::MAX, i32::MAX, vec![0u8]),
                    (32, 32, vec![64u8; 32 * 32 * 4]),
                    (16, 16, vec![128u8; 16 * 16 * 4]),
                ]
                .to_variant(),
            ),
        ]);
        let icon = build_tray_item(":1.42", DEFAULT_ITEM_PATH, &properties).icon;
        assert_eq!(icon.name(), Some("app-icon"));
        assert_eq!(
            icon.theme_path(),
            Some(std::path::Path::new("/opt/example/icons"))
        );
        for (requested, selected) in [(10, 16), (16, 16), (20, 32), (64, 32)] {
            assert_eq!(icon.pixmap(requested).unwrap().0, selected);
        }
        assert!(!valid_pixmap(-1, 1, 0));
        assert!(!valid_pixmap(i32::MAX, i32::MAX, 0));
        assert!(!valid_pixmap(1025, 1, 4 * 1025));
        assert!(valid_pixmap(1024, 1, 4 * 1024));
    }

    #[test]
    fn limits_pixmap_alternatives_and_reads_only_the_tooltip_text() {
        let sizes = vec![(1, 1, vec![255u8; 4]); 33];
        let mut properties = HashMap::from([
            ("IconPixmap".into(), sizes.to_variant()),
            ("ToolTip".into(), ("", &sizes, "Title", "Text").to_variant()),
        ]);
        let TrayIcon::Sources { pixmaps, .. } =
            icon_from_properties(&properties, "IconName", "IconPixmap")
        else {
            panic!("expected sized pixmaps");
        };
        assert_eq!(pixmaps.len(), 32);
        assert_eq!(
            tooltip_from_properties(&properties).as_deref(),
            Some("Text")
        );
        properties.insert("ToolTip".into(), ("", &sizes, "Title", "").to_variant());
        assert_eq!(
            tooltip_from_properties(&properties).as_deref(),
            Some("Title")
        );
    }

    #[test]
    fn parses_a_menu_layout_with_a_separator_and_a_submenu() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([10, 20, 30, 128]))
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let root_properties: HashMap<String, glib::Variant> = HashMap::from([
            ("label".to_owned(), "Root".to_variant()),
            ("icon-data".to_owned(), b"no image".to_vec().to_variant()),
        ]);
        let separator_properties: HashMap<String, glib::Variant> =
            HashMap::from([("type".to_owned(), "separator".to_variant())]);
        let child_properties: HashMap<String, glib::Variant> = HashMap::from([
            ("label".to_owned(), "_Open".to_variant()),
            ("enabled".to_owned(), false.to_variant()),
            ("toggle-type".to_owned(), "radio".to_variant()),
            ("toggle-state".to_owned(), (-1i32).to_variant()),
        ]);
        let submenu_properties: HashMap<String, glib::Variant> = HashMap::from([
            ("label".to_owned(), "More".to_variant()),
            ("icon-data".to_owned(), png.to_variant()),
        ]);

        let separator: RawMenuNode = (2, separator_properties, Vec::new());
        let child: RawMenuNode = (3, child_properties, Vec::new());
        let submenu: RawMenuNode = (4, submenu_properties, vec![child.to_variant()]);
        let root: RawMenuNode = (
            0,
            root_properties,
            vec![separator.to_variant(), submenu.to_variant()],
        );

        let parsed = menu_item_from_raw(&root);
        assert_eq!(parsed.label, "Root");
        assert_eq!(parsed.children.len(), 2);
        assert!(parsed.children[0].separator);
        assert_eq!(parsed.children[1].label, "More");
        assert_eq!(parsed.icon, TrayIcon::None);
        let pixmap: (i32, i32, &[u8]) = (1, 1, &[128, 10, 20, 30]);
        assert_eq!(parsed.children[1].icon.pixmap(16), Some(pixmap));
        let open = &parsed.children[1].children[0];
        assert_eq!(open.label, "Open");
        assert!(!open.enabled);
        assert_eq!(
            open.toggle,
            Some(TrayToggle {
                radio: true,
                checked: None
            })
        );
    }
}
