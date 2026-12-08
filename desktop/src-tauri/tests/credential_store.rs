mod support;

use matinier_desktop::credentials::*;
use support::{FakeClock, FakeStore, Trace};

struct FakeStop {
    trace: Trace,
    fail: bool,
}
impl SessionStop for FakeStop {
    fn stop_and_release(&mut self) -> Result<(), CredentialError> {
        self.trace.push("stop_then_close_connections");
        if self.fail {
            return Err(CredentialError::StopFailed);
        }
        self.trace.push("released");
        Ok(())
    }
}

struct FakeInput {
    trace: Trace,
    cancel: bool,
}
impl CredentialInput for FakeInput {
    fn prompt(&mut self, _: InputMode) -> Result<Option<Secret>, CredentialError> {
        self.trace.push("prompt");
        if self.cancel {
            Ok(None)
        } else {
            Secret::from_bytes(b"synthetic-key").map(Some)
        }
    }
}

#[test]
fn startup_and_status_do_not_read_and_mutation_waits_for_stop() {
    let trace = Trace::default();
    let store = FakeStore::new(trace.clone());
    let clock = FakeClock::new();
    let mut host = CredentialManager::new(store, clock.clone());
    clock.advance(30_000);
    assert_eq!(host.status(), CredentialStatus::Unknown);
    trace.assert(&[]);
    let mut stop = FakeStop {
        trace: trace.clone(),
        fail: false,
    };
    let mut input = FakeInput {
        trace: trace.clone(),
        cancel: false,
    };
    assert_eq!(host.setup(&mut input, &mut stop), Ok(Change::Saved));
    assert_eq!(host.status(), CredentialStatus::ConfiguredLastKnown);
    assert_eq!(host.delete(&mut stop), Ok(Change::Deleted));
    assert_eq!(host.status(), CredentialStatus::Missing);
    trace.assert(&[
        "stop_then_close_connections",
        "released",
        "prompt",
        "write",
        "stop_then_close_connections",
        "released",
        "delete",
    ]);
}

#[test]
fn stop_failure_blocks_storage_and_new_sessions_until_explicit_stop_succeeds() {
    let trace = Trace::default();
    let store = FakeStore::new(trace.clone());
    let mut host = CredentialManager::new(store, FakeClock::new());
    host.begin(Intent::Start, [1; 16], 1).unwrap();
    let mut stop = FakeStop {
        trace: trace.clone(),
        fail: true,
    };
    let mut input = FakeInput {
        trace: trace.clone(),
        cancel: false,
    };
    assert_eq!(
        host.replace(&mut input, &mut stop),
        Err(CredentialError::StopFailed)
    );
    assert_eq!(
        host.begin(Intent::Start, [2; 16], 2),
        Err(CredentialError::Denied)
    );
    trace.assert(&["stop_then_close_connections"]);
    stop.fail = false;
    host.stop(&mut stop).unwrap();
    host.begin(Intent::Start, [2; 16], 2).unwrap();
}

#[test]
fn cancel_write_failure_and_delete_failure_never_report_success() {
    let trace = Trace::default();
    let store = FakeStore::new(trace.clone());
    let mut host = CredentialManager::new(store.clone(), FakeClock::new());
    let mut stop = FakeStop {
        trace: trace.clone(),
        fail: false,
    };
    let mut input = FakeInput {
        trace: trace.clone(),
        cancel: true,
    };
    assert_eq!(host.replace(&mut input, &mut stop), Ok(Change::Cancelled));
    assert_eq!(host.status(), CredentialStatus::Unknown);
    trace.assert(&["stop_then_close_connections", "released", "prompt"]);
    input.cancel = false;
    store.write.set(Err(CredentialError::StoreUnavailable));
    assert_eq!(
        host.replace(&mut input, &mut stop),
        Err(CredentialError::StoreUnavailable)
    );
    assert_eq!(host.status(), CredentialStatus::Error);
    store.delete.set(Err(CredentialError::StoreUnavailable));
    assert_eq!(
        host.delete(&mut stop),
        Err(CredentialError::StoreUnavailable)
    );
    assert_ne!(host.status(), CredentialStatus::Missing);
    store.delete.set(Ok(DeleteOutcome::NotFound));
    assert_eq!(host.delete(&mut stop), Ok(Change::AlreadyMissing));
    assert_eq!(host.status(), CredentialStatus::Missing);
}
