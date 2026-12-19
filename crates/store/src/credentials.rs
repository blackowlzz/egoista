//! Port of `credentials.ts`: secrets live in the OS credential store under one
//! service name. Error texts never carry native error detail, which can contain
//! credential metadata on some platforms; values are never logged.

use crate::error::{Result, StoreError};

const SERVICE: &str = "PersonalHarness";

fn entry(reference: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(SERVICE, reference).ok()
}

/// The stored secret, or [`StoreError::CredentialNotFound`].
pub fn read_credential(reference: &str) -> Result<String> {
    entry(reference)
        .and_then(|entry| entry.get_password().ok())
        .ok_or_else(|| StoreError::CredentialNotFound(reference.to_owned()))
}

pub fn has_credential(reference: &str) -> bool {
    entry(reference).is_some_and(|entry| entry.get_password().is_ok())
}

pub fn write_credential(reference: &str, value: &str) -> Result<()> {
    entry(reference)
        .and_then(|entry| entry.set_password(value).ok())
        .ok_or_else(|| StoreError::CredentialWrite(reference.to_owned()))
}

/// Removing an already absent credential is idempotent.
pub fn remove_credential(reference: &str) {
    if let Some(entry) = entry(reference) {
        let _ = entry.delete_credential();
    }
}
