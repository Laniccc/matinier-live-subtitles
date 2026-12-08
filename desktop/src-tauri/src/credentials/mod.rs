//! Local credential lifecycle. The desktop host owns these operations.

mod input;
mod lease;
mod store;

pub use input::{CredentialInput, InputMode};
pub use lease::{Clock, Intent, Purpose, Request, SystemClock};
pub use store::{CredentialStore, DeleteOutcome, Secret};

#[cfg(all(windows, feature = "windows-runtime"))]
pub use input::WindowsNativeInput;
#[cfg(all(windows, feature = "windows-runtime"))]
pub use store::WindowsCredentialStore;

use lease::Leases;
use std::{fmt, time::Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialError {
    InvalidInput,
    TooLong,
    InputUnavailable,
    Missing,
    StoreUnavailable,
    StopFailed,
    Denied,
    Busy,
    TimedOut,
    DeliveryFailed,
}

impl CredentialError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidInput => "credential_invalid_input",
            Self::TooLong => "credential_too_long",
            Self::InputUnavailable => "credential_input_unavailable",
            Self::Missing => "credential_missing",
            Self::StoreUnavailable => "credential_store_unavailable",
            Self::StopFailed => "credential_stop_failed",
            Self::Denied => "credential_request_denied",
            Self::Busy => "credential_busy",
            Self::TimedOut => "credential_timed_out",
            Self::DeliveryFailed => "credential_delivery_failed",
        }
    }
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CredentialError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialStatus {
    Unknown,
    ConfiguredLastKnown,
    Missing,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Saved,
    Cancelled,
    Deleted,
    AlreadyMissing,
}

/// Resolve only after capture, the child, both connections and their leases have stopped.
pub trait SessionStop {
    fn stop_and_release(&mut self) -> Result<(), CredentialError>;
}

/// Proof of an admitted connection request, constructible only by this module.
pub struct ConnectionAccess(());

/// Proof of the completed stop barrier, constructible only by this module.
pub struct MutationAccess(());

/// Owns a single local store, its non-secret status and the running intent.
pub struct CredentialManager<S, C> {
    store: S,
    clock: C,
    leases: Leases,
    status: CredentialStatus,
}

impl<S: CredentialStore, C: Clock> CredentialManager<S, C> {
    pub fn new(store: S, clock: C) -> Self {
        Self {
            store,
            clock,
            leases: Leases::default(),
            status: CredentialStatus::Unknown,
        }
    }

    pub fn status(&self) -> CredentialStatus {
        self.status
    }

    pub fn setup(
        &mut self,
        input: &mut impl CredentialInput,
        stop: &mut impl SessionStop,
    ) -> Result<Change, CredentialError> {
        self.capture_and_save(InputMode::Setup, input, stop)
    }

    pub fn replace(
        &mut self,
        input: &mut impl CredentialInput,
        stop: &mut impl SessionStop,
    ) -> Result<Change, CredentialError> {
        self.capture_and_save(InputMode::Replace, input, stop)
    }

    fn capture_and_save(
        &mut self,
        mode: InputMode,
        input: &mut impl CredentialInput,
        stop: &mut impl SessionStop,
    ) -> Result<Change, CredentialError> {
        self.stop(stop)?;
        let Some(key) = input.prompt(mode)? else {
            return Ok(Change::Cancelled);
        };
        let result = self.store.write(&MutationAccess(()), &key);
        drop(key);
        match result {
            Ok(()) => {
                self.status = CredentialStatus::ConfiguredLastKnown;
                Ok(Change::Saved)
            }
            Err(_) => {
                self.status = CredentialStatus::Error;
                Err(CredentialError::StoreUnavailable)
            }
        }
    }

    pub fn delete(&mut self, stop: &mut impl SessionStop) -> Result<Change, CredentialError> {
        self.stop(stop)?;
        match self.store.delete(&MutationAccess(())) {
            Ok(outcome) => {
                self.status = CredentialStatus::Missing;
                Ok(match outcome {
                    DeleteOutcome::Deleted => Change::Deleted,
                    DeleteOutcome::NotFound => Change::AlreadyMissing,
                })
            }
            Err(_) => {
                self.status = CredentialStatus::Error;
                Err(CredentialError::StoreUnavailable)
            }
        }
    }

    pub fn stop(&mut self, stop: &mut impl SessionStop) -> Result<(), CredentialError> {
        self.leases.cancel();
        if stop.stop_and_release().is_err() {
            self.leases.block_until_stopped();
            return Err(CredentialError::StopFailed);
        }
        self.leases.stopped();
        Ok(())
    }

    /// Only called by the native host for an explicit Start or Verify action.
    pub fn begin(
        &mut self,
        intent: Intent,
        epoch: [u8; 16],
        child: u64,
    ) -> Result<(), CredentialError> {
        self.leases.begin(intent, epoch, child, self.clock.now())
    }

    /// Called after the host independently receives Provider Ready. A credential Done
    /// only acknowledges local delivery and does not indicate that a connection succeeded.
    pub fn mark_listening(&mut self, child: u64, epoch: [u8; 16]) -> Result<(), CredentialError> {
        self.leases.mark_listening(child, epoch, self.clock.now())
    }

    /// Deliver the response once on the dedicated channel, within the supplied deadline.
    /// The key is dropped before returning, including on unwind. Done carries only metadata.
    pub fn serve(
        &mut self,
        request: Request,
        deliver: impl FnOnce(&[u8], Instant) -> Result<(), CredentialError>,
    ) -> Result<(), CredentialError> {
        let deadline = self.leases.reserve(request, self.clock.now())?;
        let read = self.store.read_for_connection(&ConnectionAccess(()));
        if self.expire_due() {
            return Err(CredentialError::TimedOut);
        }
        let key = match read {
            Ok(Some(key)) => {
                self.status = CredentialStatus::ConfiguredLastKnown;
                key
            }
            Ok(None) => {
                self.leases.abandon_response();
                self.status = CredentialStatus::Missing;
                return Err(CredentialError::Missing);
            }
            Err(_) => {
                self.leases.abandon_response();
                self.status = CredentialStatus::Error;
                return Err(CredentialError::StoreUnavailable);
            }
        };
        let delivered = deliver(key.bytes(), deadline);
        drop(key);
        if self.expire_due() {
            return Err(CredentialError::TimedOut);
        }
        if delivered.is_err() {
            self.cancel();
            return Err(CredentialError::DeliveryFailed);
        }
        Ok(())
    }

    pub fn done(&mut self, request: Request) -> Result<(), CredentialError> {
        self.leases.done(request, self.clock.now())
    }

    /// Deadline for the future pipe owner's watchdog. No key persists until this deadline.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.leases.next_deadline()
    }

    /// Call when the deadline is due. If true, the host must stop the old child.
    pub fn expire_due(&mut self) -> bool {
        self.leases.expire_due(self.clock.now())
    }

    pub fn cancel(&mut self) {
        self.leases.cancel();
    }

    /// Native host acknowledgement after the specified child and connections are closed.
    pub fn child_exited(&mut self, child: u64, epoch: [u8; 16]) -> Result<(), CredentialError> {
        self.leases.child_exited(child, epoch)
    }
}

#[cfg(all(windows, feature = "windows-runtime"))]
impl CredentialManager<WindowsCredentialStore, SystemClock> {
    pub fn windows() -> Self {
        Self::new(WindowsCredentialStore, SystemClock)
    }
}
