use std::io::{Read, Write};
use std::time::{Duration, Instant};

use super::protocol::write_exact;
use super::{SidecarError as Error, SidecarResult as Result};
use crate::audio::Epoch;
use crate::credentials::{
    Clock, CredentialError, CredentialManager, CredentialStore, Purpose, Request,
};

pub const MKEY_BYTES: usize = 44;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChildMessage {
    Request(Request),
    Done(Request),
}

pub fn read_message(
    reader: &mut impl Read,
    child: u64,
    epoch: Epoch,
) -> Result<Option<ChildMessage>> {
    read_timed_message(reader, child, epoch, |_| {})
}

pub fn read_timed_message(
    reader: &mut impl Read,
    child: u64,
    epoch: Epoch,
    mut partial: impl FnMut(Option<Instant>),
) -> Result<Option<ChildMessage>> {
    let mut head = [0; MKEY_BYTES];
    let count = reader.read(&mut head[..1]).map_err(|_| Error::Pipe)?;
    if count == 0 {
        return Ok(None);
    }
    let deadline = Instant::now() + Duration::from_millis(100);
    partial(Some(deadline));
    reader.read_exact(&mut head[1..]).map_err(|_| Error::Pipe)?;
    if Instant::now() >= deadline {
        return Err(Error::Deadline);
    }
    partial(None);
    decode(&head, child, epoch).map(Some)
}

pub fn decode(head: &[u8; MKEY_BYTES], child: u64, epoch: Epoch) -> Result<ChildMessage> {
    if &head[..4] != b"MKEY"
        || head[4] != 1
        || head[7] != 0
        || head[8..24] != epoch
        || head[40..44] != [0; 4]
        || head[24..40] == [0; 16]
        || epoch == [0; 16]
        || child == 0
    {
        return Err(Error::Protocol);
    }
    let purpose = match head[6] {
        1 => Purpose::AsrConnect,
        2 => Purpose::TranslationConnect,
        3 => Purpose::VerifyAsr,
        4 => Purpose::VerifyTranslation,
        5 => Purpose::TranslationRequest,
        _ => return Err(Error::Protocol),
    };
    let request = Request {
        child,
        epoch,
        id: head[24..40].try_into().unwrap(),
        purpose,
    };
    match head[5] {
        1 => Ok(ChildMessage::Request(request)),
        3 => Ok(ChildMessage::Done(request)),
        _ => Err(Error::Protocol),
    }
}

fn response(request: Request, status: u8, length: usize) -> [u8; MKEY_BYTES] {
    let mut head = [0; MKEY_BYTES];
    head[..4].copy_from_slice(b"MKEY");
    head[4..8].copy_from_slice(&[1, 2, request.purpose as u8, status]);
    head[8..24].copy_from_slice(&request.epoch);
    head[24..40].copy_from_slice(&request.id);
    head[40..42].copy_from_slice(&(length as u16).to_le_bytes());
    head
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelStep {
    Delivered,
    Rejected,
    Released,
}

pub fn dispatch<S: CredentialStore, C: Clock>(
    manager: &mut CredentialManager<S, C>,
    write: &mut impl Write,
    message: ChildMessage,
    can_deliver: impl Fn() -> bool,
) -> Result<ChannelStep> {
    if !can_deliver() {
        return Err(Error::Credentials);
    }
    match message {
        ChildMessage::Done(request) => manager
            .done(request)
            .map(|_| ChannelStep::Released)
            .map_err(|_| Error::Credentials),
        ChildMessage::Request(request) => {
            let result = manager.serve(request, |key, deadline| {
                if !can_deliver() {
                    return Err(CredentialError::DeliveryFailed);
                }
                write_exact(write, &response(request, 0, key.len()), deadline)
                    .and_then(|_| {
                        if can_deliver() {
                            write_exact(write, key, deadline)
                        } else {
                            Err(Error::Credentials)
                        }
                    })
                    .map_err(|_| CredentialError::DeliveryFailed)
            });
            let status = match result {
                Ok(()) => return Ok(ChannelStep::Delivered),
                Err(CredentialError::Missing) => 1,
                Err(CredentialError::Denied | CredentialError::Busy) => 2,
                Err(CredentialError::StoreUnavailable) => 3,
                Err(_) => return Err(Error::Credentials),
            };
            if !can_deliver() {
                return Err(Error::Credentials);
            }
            write_exact(
                write,
                &response(request, status, 0),
                Instant::now() + Duration::from_millis(100),
            )
            .map(|_| ChannelStep::Rejected)
        }
    }
}

const _: () = assert!(
    MKEY_BYTES + crate::contract::CREDENTIAL_KEY_BYTES
        <= crate::contract::CREDENTIAL_RESPONSE_BYTES
);
