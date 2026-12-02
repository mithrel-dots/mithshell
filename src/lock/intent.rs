/// Which request is authoritative while acquiring, authenticating or releasing.
/// The compositor acknowledgement and the exit ticket are independent gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockIntent {
    Hold,
    Exit { ticket: u64, ready: bool },
    Ending { relock: bool },
}

impl LockIntent {
    pub fn accepts_auth(self, current: u64, busy: bool, incoming: u64) -> bool {
        self == Self::Hold && super::auth_event_is_current(current, busy, incoming)
    }

    pub fn request_lock(&mut self) {
        *self = match *self {
            Self::Ending { .. } => Self::Ending { relock: true },
            _ => Self::Hold,
        };
    }

    pub fn request_unlock(&mut self, ticket: u64) -> bool {
        match self {
            Self::Hold => {
                *self = Self::Exit {
                    ticket,
                    ready: false,
                };
                true
            }
            Self::Ending { .. } | Self::Exit { .. } => false,
        }
    }

    /// During native release a newer trusted request may suppress a queued
    /// relock only if it is still valid when the compositor confirms release.
    pub fn relock_after_release(self, cancel: Option<&super::logind::TrustedUnlock>) -> bool {
        self == Self::Ending { relock: true } && cancel.is_none_or(|grant| !grant.is_validated())
    }

    pub fn finish_exit(&mut self, ticket: u64, acquired: bool) -> bool {
        match self {
            Self::Exit {
                ticket: active,
                ready,
            } if *active == ticket => {
                *ready = true;
                if acquired {
                    *self = Self::Ending { relock: false };
                }
                acquired
            }
            _ => false,
        }
    }
}
