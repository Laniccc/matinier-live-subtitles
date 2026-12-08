use super::{ConnectionAccess, CredentialError, MutationAccess};
use crate::contract::CREDENTIAL_KEY_BYTES;
use std::{
    fmt,
    sync::atomic::{Ordering, compiler_fence},
};

pub trait CredentialStore {
    fn read_for_connection(
        &mut self,
        proof: &ConnectionAccess,
    ) -> Result<Option<Secret>, CredentialError>;
    fn write(&mut self, proof: &MutationAccess, key: &Secret) -> Result<(), CredentialError>;
    fn delete(&mut self, proof: &MutationAccess) -> Result<DeleteOutcome, CredentialError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeleteOutcome {
    Deleted,
    NotFound,
}

/// Volatile stores cover only this allocation. Windows and other owners can have copies.
pub(super) fn wipe<T: Copy + Default>(data: &mut [T]) {
    for element in data {
        // SAFETY: each element is uniquely borrowed and valid for one store.
        unsafe { std::ptr::write_volatile(element, T::default()) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// One owned buffer, with no Clone, string conversion or value-bearing formatting.
pub struct Secret {
    data: Box<[u8]>,
    len: usize,
}

impl Secret {
    fn empty_buffer() -> Self {
        Self {
            data: vec![0; CREDENTIAL_KEY_BYTES].into_boxed_slice(),
            len: 0,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CredentialError> {
        if bytes.len() > CREDENTIAL_KEY_BYTES {
            return Err(CredentialError::TooLong);
        }
        let text = std::str::from_utf8(bytes).map_err(|_| CredentialError::InvalidInput)?;
        if !valid_characters(text.chars()) {
            return Err(CredentialError::InvalidInput);
        }
        let mut key = Self::empty_buffer();
        key.data[..bytes.len()].copy_from_slice(bytes);
        key.len = bytes.len();
        Ok(key)
    }

    pub fn from_utf16(units: &[u16]) -> Result<Self, CredentialError> {
        validate_utf16(units)?;
        let mut key = Self::empty_buffer();
        for item in char::decode_utf16(units.iter().copied()) {
            let ch = item.map_err(|_| CredentialError::InvalidInput)?;
            let end = key.len + ch.len_utf8();
            ch.encode_utf8(&mut key.data[key.len..end]);
            key.len = end;
        }
        Ok(key)
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted credential]")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.data);
    }
}

fn valid_characters(chars: impl Iterator<Item = char>) -> bool {
    let mut non_whitespace = false;
    for ch in chars {
        if ch.is_control() {
            return false;
        }
        non_whitespace |= !ch.is_whitespace();
    }
    non_whitespace
}

pub(super) fn validate_utf16(units: &[u16]) -> Result<(), CredentialError> {
    if units.len() > CREDENTIAL_KEY_BYTES {
        return Err(CredentialError::TooLong);
    }
    let mut len = 0;
    let mut non_whitespace = false;
    for item in char::decode_utf16(units.iter().copied()) {
        let ch = item.map_err(|_| CredentialError::InvalidInput)?;
        if ch.is_control() {
            return Err(CredentialError::InvalidInput);
        }
        len += ch.len_utf8();
        if len > CREDENTIAL_KEY_BYTES {
            return Err(CredentialError::TooLong);
        }
        non_whitespace |= !ch.is_whitespace();
    }
    if !non_whitespace {
        return Err(CredentialError::InvalidInput);
    }
    Ok(())
}

#[cfg(all(windows, feature = "windows-runtime"))]
mod windows_store {
    use super::*;
    use std::{ffi::c_void, ptr::NonNull};
    use windows::{
        Win32::{
            Foundation::ERROR_NOT_FOUND,
            Security::Credentials::{
                CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
                CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
            },
        },
        core::{HRESULT, PCWSTR, PWSTR, w},
    };

    const TARGET: PCWSTR = w!("Matinier/Bailian/default");

    pub struct WindowsCredentialStore;

    struct ReadResult(NonNull<CREDENTIALW>);

    impl Drop for ReadResult {
        fn drop(&mut self) {
            // SAFETY: CredReadW returned this uniquely owned allocation. The blob, if present,
            // is in that allocation. Clear the writable returned copy before calling CredFree.
            unsafe {
                let cred = self.0.as_mut();
                let size = cred.CredentialBlobSize as usize;
                if !cred.CredentialBlob.is_null() && size <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize
                {
                    wipe(std::slice::from_raw_parts_mut(cred.CredentialBlob, size));
                }
                CredFree(self.0.as_ptr().cast::<c_void>());
            }
        }
    }

    fn is_missing(code: HRESULT) -> bool {
        code == HRESULT::from_win32(ERROR_NOT_FOUND.0)
    }

    impl CredentialStore for WindowsCredentialStore {
        fn read_for_connection(
            &mut self,
            _: &ConnectionAccess,
        ) -> Result<Option<Secret>, CredentialError> {
            let mut raw = std::ptr::null_mut();
            // SAFETY: the static target is NUL terminated and raw points to writable storage.
            if let Err(error) = unsafe { CredReadW(TARGET, CRED_TYPE_GENERIC, None, &mut raw) } {
                return if is_missing(error.code()) {
                    Ok(None)
                } else {
                    Err(CredentialError::StoreUnavailable)
                };
            }
            let allocation =
                ReadResult(NonNull::new(raw).ok_or(CredentialError::StoreUnavailable)?);
            // SAFETY: the allocation stays live through validation and the single copy.
            let record = unsafe { allocation.0.as_ref() };
            let size = record.CredentialBlobSize as usize;
            if size == 0 || size > CREDENTIAL_KEY_BYTES || record.CredentialBlob.is_null() {
                return Err(CredentialError::StoreUnavailable);
            }
            let blob = unsafe { std::slice::from_raw_parts(record.CredentialBlob, size) };
            Secret::from_bytes(blob)
                .map(Some)
                .map_err(|_| CredentialError::StoreUnavailable)
        }

        fn write(&mut self, _: &MutationAccess, key: &Secret) -> Result<(), CredentialError> {
            let record = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: PWSTR(TARGET.0.cast_mut()),
                CredentialBlobSize: key.len as u32,
                CredentialBlob: key.bytes().as_ptr().cast_mut(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                ..Default::default()
            };
            // SAFETY: CredWriteW treats the supplied record and blob as input. Both live through
            // the synchronous call. No fallback file or other credential target is used.
            unsafe { CredWriteW(&record, 0) }.map_err(|_| CredentialError::StoreUnavailable)
        }

        fn delete(&mut self, _: &MutationAccess) -> Result<DeleteOutcome, CredentialError> {
            // SAFETY: valid static target plus documented generic type and reserved flags.
            match unsafe { CredDeleteW(TARGET, CRED_TYPE_GENERIC, None) } {
                Ok(()) => Ok(DeleteOutcome::Deleted),
                Err(error) if is_missing(error.code()) => Ok(DeleteOutcome::NotFound),
                Err(_) => Err(CredentialError::StoreUnavailable),
            }
        }
    }
}

#[cfg(all(windows, feature = "windows-runtime"))]
pub use windows_store::WindowsCredentialStore;
