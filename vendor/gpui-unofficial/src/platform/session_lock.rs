//! Explicit authority for a Wayland session lock. A window key can only
//! select a surface role; it cannot authorize releasing the lock.
use std::sync::Arc;

/// One pre-lock output image, kept in anonymous shared memory.
pub struct CaptureFrame {
    /// Primary connection's generation of the captured output.
    pub output: u64,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Anonymous file containing tightly packed ARGB8888 pixels.
    pub file: std::fs::File,
}

/// Cancel unfinished captures when the lock deadline expires.
pub struct CaptureRequest {
    cancel: Box<dyn FnMut()>,
    current: Box<dyn Fn() -> bool>,
}

impl CaptureRequest {
    /// Create a request with an owner-supplied cleanup function.
    pub fn new(cancel: impl FnMut() + 'static, current: impl Fn() -> bool + 'static) -> Self {
        Self {
            cancel: Box::new(cancel),
            current: Box::new(current),
        }
    }

    /// Whether a lock-state change has invalidated this capture.
    pub fn is_current(&self) -> bool {
        (self.current)()
    }
}

impl Drop for CaptureRequest {
    fn drop(&mut self) {
        (self.cancel)();
    }
}

/// A batch completes once the compositor has answered for every output.
pub type CaptureNotify = Box<dyn FnOnce(Vec<CaptureFrame>) + Send>;

/// Fresh, identity-compared key minted by the platform for each acquisition.
#[derive(Clone, Debug, Default)]
pub struct SurfaceKey(Arc<()>);

impl PartialEq for SurfaceKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for SurfaceKey {}

/// Protocol events for exactly one request. Lost protection is never a release.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    /// The compositor has processed the request without an immediate denial.
    /// Clients may attach surfaces; this is not a lock acknowledgement.
    ReadyForSurfaces,
    /// The compositor has presented a secure frame on all outputs.
    Locked,
    /// The compositor finished the request without ever acknowledging a lock.
    Denied,
    /// The compositor processed the authorized unlock (wl_display.sync).
    Released,
    /// The connection or an already acknowledged lock was unexpectedly lost.
    Lost,
}

/// Deliver to the frontend's event queue; do not run UI code from a wire callback.
pub type Notify = Box<dyn Fn(Event)>;

/// Dropping this capability must never send unlock_and_destroy.
pub trait SessionLock {
    /// Only the issuing connection accepts this role, and only while active.
    fn surface_kind(&self) -> crate::WindowKind;
    /// Send an authorized release. A successful send is not a release ACK.
    fn unlock(&self) -> anyhow::Result<()>;
}
