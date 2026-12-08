#[path = "support/delivery_assertion.rs"]
mod delivery_assertion;

use delivery_assertion::{MISMATCH, assert_delivered_key};
use std::panic::{catch_unwind, set_hook, take_hook};

#[test]
fn credential_mismatch_panic_contains_only_the_fixed_diagnostic() {
    let actual = "synthetic-delivery-actual-921";
    let expected = "synthetic-delivery-expected-634";

    // This integration test has its own executable and is its only test.
    // Silence the default hook before triggering the deliberately failing assertion.
    let previous_hook = take_hook();
    set_hook(Box::new(|_| {}));
    let outcome = catch_unwind(|| assert_delivered_key(actual.as_bytes(), expected.as_bytes()));
    set_hook(previous_hook);

    let Err(payload) = outcome else {
        panic!("W0-K delivery mismatch did not fail");
    };
    let diagnostic = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    let Some(diagnostic) = diagnostic else {
        panic!("W0-K delivery mismatch diagnostic has an unexpected type");
    };
    assert!(
        !diagnostic.contains(actual) && !diagnostic.contains(expected),
        "W0-K delivery mismatch diagnostic contains credential data"
    );
    assert!(
        diagnostic == MISMATCH,
        "W0-K delivery mismatch diagnostic is not the fixed message"
    );
}
