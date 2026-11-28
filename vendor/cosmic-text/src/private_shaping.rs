#[cfg(feature = "std")]
use core::cell::Cell;

#[cfg(feature = "std")]
std::thread_local! {
    static PRIVATE: Cell<bool> = const { Cell::new(false) };
}

/// Runs synchronous shaping without source-text diagnostics or text cache keys.
#[cfg(feature = "std")]
pub fn with_private_shaping<T>(shape: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PRIVATE.set(self.0);
        }
    }

    let _restore = Restore(PRIVATE.replace(true));
    shape()
}

/// Whether this thread is currently shaping private text.
#[inline]
pub fn is_private_shaping() -> bool {
    #[cfg(feature = "std")]
    return PRIVATE.get();
    #[cfg(not(feature = "std"))]
    false
}
