use std::cell::Cell;

use gpui::session_lock::{Event, Notify, SessionLock, SurfaceKey};
use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_surface_v1::ExtSessionLockSurfaceV1;

use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Pending,
    Acquired,
    Releasing,
    Ended,
    Lost,
}

pub(in crate::linux::wayland) struct NativeLock {
    key: SurfaceKey,
    proxy: ext_session_lock_v1::ExtSessionLockV1,
    phase: Cell<Phase>,
    notify: Notify,
    qh: QueueHandle<WaylandClientStatePtr>,
}

impl WaylandConnection {
    pub(crate) fn session_lock_socket(&self) -> anyhow::Result<std::os::fd::OwnedFd> {
        use std::os::fd::AsFd as _;
        let state = self.0.borrow();
        let manager = state
            .globals
            .lock_manager
            .as_ref()
            .context("no session lock manager")?;
        let backend = manager
            .backend()
            .upgrade()
            .context("lock connection closed")?;
        Ok(Connection::from_backend(backend)
            .as_fd()
            .try_clone_to_owned()?)
    }

    pub(crate) fn supports_session_lock(&self) -> bool {
        self.0.borrow().globals.lock_manager.is_some()
    }

    pub(crate) fn request_session_lock(
        &self,
        notify: Notify,
    ) -> anyhow::Result<Rc<dyn SessionLock>> {
        let state = self.0.borrow();
        let globals = &state.globals;
        let mut active = globals.session_lock.borrow_mut();
        anyhow::ensure!(active.is_none(), "another lock request is active");
        let manager = globals
            .lock_manager
            .as_ref()
            .context("ext-session-lock-v1 is unavailable")?;
        let backend = manager.backend().upgrade().context("lock connection closed")?;
        let conn = Connection::from_backend(backend);
        let lock = Rc::new(NativeLock {
            key: SurfaceKey::default(),
            proxy: manager.lock(&globals.qh, ()),
            notify,
            phase: Cell::new(Phase::Pending),
            qh: globals.qh.clone(),
        });
        // Drain immediate denials before sending requests on an inert lock.
        conn.display().sync(&globals.qh, (lock.key.clone(), Phase::Pending));
        *active = Some(lock.clone());
        drop(active);
        drop(state);
        // Stop a text-input session left enabled by a previously focused view.
        WaylandClientStatePtr(Rc::downgrade(&self.0)).disable_ime();
        Ok(lock)
    }
}

impl NativeLock {
    pub(super) fn lost(&self) {
        self.phase.set(Phase::Lost);
        (self.notify)(Event::Lost);
    }

    pub(in crate::linux::wayland) fn surface(
        &self,
        key: &SurfaceKey,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) -> anyhow::Result<ExtSessionLockSurfaceV1> {
        anyhow::ensure!(
            key == &self.key && matches!(self.phase.get(), Phase::Pending | Phase::Acquired),
            "stale lock surface request"
        );
        Ok(self
            .proxy
            .get_lock_surface(surface, output, &self.qh, surface.id()))
    }
}

impl SessionLock for NativeLock {
    fn surface_kind(&self) -> WindowKind {
        WindowKind::SessionLock(self.key.clone())
    }

    fn unlock(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.phase.get() == Phase::Acquired,
            "no acknowledged lock to release"
        );
        let backend = self
            .proxy
            .backend()
            .upgrade()
            .context("lock connection closed")?;
        let connection = Connection::from_backend(backend);
        self.phase.set(Phase::Releasing);
        self.proxy.unlock_and_destroy();
        // The Wayland event source flushes both requests, retrying on backpressure.
        connection.display().sync(&self.qh, (self.key.clone(), Phase::Releasing));
        Ok(())
    }
}

delegate_noop!(WaylandClientStatePtr: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        proxy: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let active = this.get_client().borrow().globals.session_lock.clone();
        let Some(lock) = active.borrow().clone().filter(|lock| &lock.proxy == proxy) else {
            return;
        };
        match (event, lock.phase.get()) {
            (ext_session_lock_v1::Event::Locked, Phase::Pending) => {
                lock.phase.set(Phase::Acquired);
                (lock.notify)(Event::Locked);
            }
            (ext_session_lock_v1::Event::Finished, Phase::Pending) => {
                proxy.destroy();
                lock.phase.set(Phase::Ended);
                active.borrow_mut().take();
                (lock.notify)(Event::Denied);
            }
            (ext_session_lock_v1::Event::Finished, Phase::Acquired) => {
                // Do not send a release on an unexpected revocation. The
                // compositor owns recovery; no queued PAM grant may act here.
                lock.lost();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, (SurfaceKey, Phase)> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        (key, barrier): &(SurfaceKey, Phase),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let active = this.get_client().borrow().globals.session_lock.clone();
        if *barrier == Phase::Pending {
            if let Some(lock) = active.borrow().as_ref().filter(|lock| {
                &lock.key == key && matches!(lock.phase.get(), Phase::Pending | Phase::Acquired)
            }) {
                (lock.notify)(Event::ReadyForSurfaces);
            }
            return;
        }
        let lock = active
            .borrow_mut()
            .take_if(|lock| &lock.key == key && lock.phase.get() == Phase::Releasing);
        if let Some(lock) = lock {
            if let Some(watch) = &this.get_client().borrow().globals.lock_watch {
                watch.released();
            }
            lock.phase.set(Phase::Ended);
            (lock.notify)(Event::Released);
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, ObjectId> for WaylandClientStatePtr {
    fn event(
        this: &mut Self,
        _: &ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            let window = this.get_client().borrow().windows.get(id).cloned();
            if let Some(window) = window {
                window.configure_lock(serial, width, height);
            }
        }
    }
}
