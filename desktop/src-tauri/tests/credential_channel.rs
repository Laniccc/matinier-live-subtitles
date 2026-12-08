use matinier_desktop::backend::credential_channel::{
    ChannelStep, ChildMessage, decode, dispatch, read_message,
};
use matinier_desktop::credentials::{
    Clock, ConnectionAccess, CredentialError, CredentialManager, CredentialStore, DeleteOutcome,
    Intent, MutationAccess, Purpose, Request, Secret,
};
use std::io::Cursor;
use std::time::Instant;

struct FakeClock(Instant);
impl Clock for FakeClock {
    fn now(&self) -> Instant {
        self.0
    }
}
struct Store;
impl CredentialStore for Store {
    fn read_for_connection(
        &mut self,
        _: &ConnectionAccess,
    ) -> Result<Option<Secret>, CredentialError> {
        Secret::from_bytes(b"fixture-auth").map(Some)
    }
    fn write(&mut self, _: &MutationAccess, _: &Secret) -> Result<(), CredentialError> {
        panic!("unexpected-store-write")
    }
    fn delete(&mut self, _: &MutationAccess) -> Result<DeleteOutcome, CredentialError> {
        panic!("unexpected-store-delete")
    }
}

#[test]
fn fixed_mkey_reference_vector_owner_and_delivery_lifecycle() {
    let epoch = std::array::from_fn(|i| i as u8 + 1);
    let request = Request {
        child: 7,
        epoch,
        id: [3; 16],
        purpose: Purpose::AsrConnect,
    };
    let mut wire = [0_u8; 44];
    wire[..8].copy_from_slice(b"MKEY\x01\x01\x01\x00");
    wire[8..24].copy_from_slice(&epoch);
    wire[24..40].fill(3);
    let expected =
        "4d4b4559010101000102030405060708090a0b0c0d0e0f100303030303030303030303030303030300000000";
    assert!(
        wire.iter().map(|i| format!("{i:02x}")).collect::<String>() == expected,
        "mkey-common-reference-vector"
    );
    assert_eq!(
        read_message(&mut Cursor::new(wire), 7, epoch)
            .ok()
            .flatten(),
        Some(ChildMessage::Request(request)),
        "mkey-bound-child"
    );
    assert!(decode(&wire, 7, [0; 16]).is_err(), "mkey-other-epoch");
    let mut manager = CredentialManager::new(Store, FakeClock(Instant::now()));
    manager.begin(Intent::Start, epoch, 7).expect("mkey-admit");
    let mut response = Vec::new();
    assert_eq!(
        dispatch(
            &mut manager,
            &mut response,
            ChildMessage::Request(request),
            || true
        )
        .ok(),
        Some(ChannelStep::Delivered),
        "mkey-one-delivery"
    );
    assert!(response.len() == 44 + 12, "mkey-encoded-bounded-response");
    response.fill(0);
    assert!(
        manager.mark_listening(7, epoch).is_err(),
        "mkey-done-not-yet"
    );
    response.clear();
    assert_eq!(
        dispatch(
            &mut manager,
            &mut response,
            ChildMessage::Done(request),
            || true
        )
        .ok(),
        Some(ChannelStep::Released),
        "mkey-confirm-release"
    );
    assert!(
        dispatch(
            &mut manager,
            &mut response,
            ChildMessage::Done(request),
            || true
        )
        .is_err(),
        "mkey-reject-repeated-done"
    );
    assert!(response.is_empty(), "mkey-no-replay");
}
