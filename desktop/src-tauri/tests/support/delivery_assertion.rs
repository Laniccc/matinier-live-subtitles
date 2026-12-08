pub const MISMATCH: &str = "W0-K-DELIVERY-MISMATCH credential.delivery";

pub fn assert_delivered_key(actual: &[u8], expected: &[u8]) {
    assert!(actual == expected, "{MISMATCH}");
}
