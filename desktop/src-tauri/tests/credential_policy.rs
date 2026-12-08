use matinier_desktop::credentials::{CredentialError, Secret};

#[test]
fn credential_content_is_validated_without_including_it_in_errors() {
    for bytes in [
        b"".as_slice(),
        b"a\0b",
        b"line\nbreak",
        b"\xff",
        b"  ",
        b"\x7f",
    ] {
        assert!(
            matches!(
                Secret::from_bytes(bytes),
                Err(CredentialError::InvalidInput)
            ),
            "W0-K invalid UTF-8 input classification"
        );
    }
    assert!(
        matches!(
            Secret::from_bytes(&[b'a'; 1025]),
            Err(CredentialError::TooLong)
        ),
        "W0-K UTF-8 over-limit classification"
    );
    assert!(
        Secret::from_bytes(&[b'a'; 1024]).is_ok(),
        "W0-K UTF-8 boundary acceptance"
    );
    assert!(
        Secret::from_utf16(&[0xd800]).is_err(),
        "W0-K malformed UTF-16 rejection"
    );
    assert!(
        Secret::from_utf16(&[0x4e2d; 341]).is_ok(),
        "W0-K UTF-16 boundary acceptance"
    );
    assert!(
        matches!(
            Secret::from_utf16(&[0x4e2d; 342]),
            Err(CredentialError::TooLong)
        ),
        "W0-K UTF-16 over-limit classification"
    );
    let first = Secret::from_bytes(b"synthetic-marker").unwrap();
    let second = Secret::from_bytes(b"different-value").unwrap();
    assert!(
        format!("{first:?}") == "[redacted credential]"
            && format!("{second:?}") == "[redacted credential]",
        "W0-K credential Debug redaction"
    );
}
