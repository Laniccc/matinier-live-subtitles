#[path = "support/delivery_assertion.rs"]
mod delivery_assertion;
mod support;

use delivery_assertion::assert_delivered_key;
use matinier_desktop::credentials::*;
use support::{FakeClock, FakeStore, Trace};

fn request(child: u64, epoch: u8, id: u8, purpose: Purpose) -> Request {
    Request {
        child,
        epoch: [epoch; 16],
        id: [id; 16],
        purpose,
    }
}

#[test]
fn live_text_translation_uses_one_fresh_lease_per_request() {
    let trace = Trace::default();
    let mut host = CredentialManager::new(FakeStore::new(trace.clone()), FakeClock::new());
    let delivery = |_: &[u8], _| Ok(());
    let first = request(1, 1, 3, Purpose::TranslationRequest);
    host.begin(Intent::Start, [1; 16], 1).unwrap();
    assert_eq!(host.serve(first, delivery), Err(CredentialError::Denied));
    for startup in [
        request(1, 1, 1, Purpose::AsrConnect),
        request(1, 1, 2, Purpose::TranslationConnect),
    ] {
        host.serve(startup, delivery).unwrap();
        host.done(startup).unwrap();
    }
    host.mark_listening(1, [1; 16]).unwrap();
    let next = request(1, 1, 4, Purpose::TranslationRequest);
    host.serve(first, delivery).unwrap();
    assert_eq!(host.serve(next, delivery), Err(CredentialError::Busy));
    host.done(first).unwrap();
    host.serve(next, delivery).unwrap();
    host.done(next).unwrap();
    assert_eq!(host.serve(first, delivery), Err(CredentialError::Denied));
    assert_eq!(host.serve(next, delivery), Err(CredentialError::Denied));
    host.cancel();
    assert_eq!(
        host.serve(request(1, 1, 5, Purpose::TranslationRequest), delivery),
        Err(CredentialError::Denied)
    );
    trace.assert(&["read", "read", "read", "read"]);
}

#[test]
fn only_matching_intent_epoch_child_and_unused_request_can_read() {
    let trace = Trace::default();
    let mut host = CredentialManager::new(FakeStore::new(trace.clone()), FakeClock::new());
    let attempt = request(1, 1, 1, Purpose::AsrConnect);
    let delivery = |_: &[u8], _| Ok(());
    assert_eq!(host.serve(attempt, delivery), Err(CredentialError::Denied));
    host.begin(Intent::Start, [1; 16], 1).unwrap();
    for wrong in [
        request(2, 1, 1, Purpose::AsrConnect),
        request(1, 2, 1, Purpose::AsrConnect),
        request(1, 1, 0, Purpose::AsrConnect),
        request(1, 1, 1, Purpose::VerifyAsr),
    ] {
        assert_eq!(host.serve(wrong, delivery), Err(CredentialError::Denied));
    }
    trace.assert(&[]);
    host.serve(attempt, |key, _| {
        assert_delivered_key(key, b"only-in-memory");
        Ok(())
    })
    .unwrap();
    let next = request(1, 1, 2, Purpose::AsrConnect);
    assert_eq!(host.serve(next, delivery), Err(CredentialError::Busy));
    assert_eq!(host.done(next), Err(CredentialError::Denied));
    host.done(attempt).unwrap();
    assert_eq!(host.serve(attempt, delivery), Err(CredentialError::Denied));
    host.serve(next, delivery).unwrap();
    host.done(next).unwrap();
    assert_eq!(
        host.serve(request(1, 1, 3, Purpose::AsrConnect), delivery),
        Err(CredentialError::Denied)
    );
    host.mark_listening(1, [1; 16]).unwrap();
    assert_eq!(
        host.serve(request(1, 1, 3, Purpose::TranslationConnect), delivery),
        Err(CredentialError::Denied)
    );
    trace.assert(&["read", "read"]);
}

#[test]
fn a_cancelled_timed_out_or_failed_delivery_is_not_replayed() {
    let trace = Trace::default();
    let clock = FakeClock::new();
    let mut host = CredentialManager::new(FakeStore::new(trace.clone()), clock.clone());
    host.begin(Intent::Start, [1; 16], 1).unwrap();
    let attempt = request(1, 1, 1, Purpose::AsrConnect);
    host.serve(attempt, |_, _| Ok(())).unwrap();
    clock.advance(5000);
    assert!(host.expire_due());
    assert_eq!(host.done(attempt), Err(CredentialError::Denied));
    assert_eq!(
        host.begin(Intent::Start, [2; 16], 2),
        Err(CredentialError::Denied)
    );
    host.child_exited(1, [1; 16]).unwrap();
    host.begin(Intent::Start, [2; 16], 2).unwrap();
    assert_eq!(
        host.serve(attempt, |_, _| Ok(())),
        Err(CredentialError::Denied)
    );
    let attempt = request(2, 2, 1, Purpose::AsrConnect);
    assert_eq!(
        host.serve(attempt, |_, _| Err(CredentialError::DeliveryFailed)),
        Err(CredentialError::DeliveryFailed)
    );
    assert_eq!(
        host.serve(attempt, |_, _| Ok(())),
        Err(CredentialError::Denied)
    );
    host.child_exited(2, [2; 16]).unwrap();
    host.begin(Intent::Verify, [3; 16], 3).unwrap();
    host.cancel();
    assert_eq!(
        host.serve(request(3, 3, 1, Purpose::VerifyAsr), |_, _| Ok(())),
        Err(CredentialError::Denied)
    );
    trace.assert(&["read", "read"]);
}

#[test]
fn missing_and_verification_use_finite_independent_budgets() {
    let trace = Trace::default();
    let clock = FakeClock::new();
    let store = FakeStore::new(trace.clone());
    store.read.set(Ok(false));
    let mut host = CredentialManager::new(store.clone(), clock.clone());
    host.begin(Intent::Verify, [1; 16], 1).unwrap();
    let asr = request(1, 1, 1, Purpose::VerifyAsr);
    assert_eq!(
        host.serve(asr, |_, _| unreachable!()),
        Err(CredentialError::Missing)
    );
    assert_eq!(host.status(), CredentialStatus::Missing);
    assert_eq!(
        host.serve(request(1, 1, 2, Purpose::VerifyAsr), |_, _| unreachable!()),
        Err(CredentialError::Denied)
    );
    store.read.set(Ok(true));
    let translate = request(1, 1, 2, Purpose::VerifyTranslation);
    clock.advance(29_999);
    assert_eq!(
        host.serve(translate, |_, _| {
            clock.advance(1);
            Ok(())
        }),
        Err(CredentialError::TimedOut)
    );
    assert_eq!(
        host.serve(translate, |_, _| unreachable!()),
        Err(CredentialError::Denied)
    );
    trace.assert(&["read", "read"]);
}

#[test]
fn a_store_error_never_delivers_and_cannot_be_retried_with_the_same_id() {
    let trace = Trace::default();
    let store = FakeStore::new(trace.clone());
    store.read.set(Err(CredentialError::StoreUnavailable));
    let mut host = CredentialManager::new(store.clone(), FakeClock::new());
    host.begin(Intent::Start, [1; 16], 1).unwrap();
    let source = request(1, 1, 1, Purpose::AsrConnect);
    assert_eq!(
        host.serve(source, |_, _| unreachable!()),
        Err(CredentialError::StoreUnavailable)
    );
    assert_eq!(host.status(), CredentialStatus::Error);
    assert_eq!(
        host.serve(source, |_, _| unreachable!()),
        Err(CredentialError::Denied)
    );
    store.read.set(Ok(true));
    let translation = request(1, 1, 2, Purpose::TranslationConnect);
    host.serve(translation, |_, _| Ok(())).unwrap();
    host.done(translation).unwrap();
    assert_eq!(
        host.serve(
            request(1, 1, 3, Purpose::TranslationConnect),
            |_, _| unreachable!()
        ),
        Err(CredentialError::Denied)
    );
    assert_eq!(
        host.mark_listening(1, [1; 16]),
        Err(CredentialError::Denied)
    );
    trace.assert(&["read", "read"]);
}
