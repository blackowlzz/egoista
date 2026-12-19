use thiserror::Error;

/// Every failure the persistence layer reports.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Another process (the core server or a maintenance command) holds the data lease.
    #[error(
        "Close {product} and its core server before running history maintenance or opening this data folder again.",
        product = crate::PRODUCT_NAME
    )]
    DataLeaseHeld,
    #[error("Close the legacy app before migrating its history database.")]
    LegacyDatabaseBusy,
    #[error("thread not found")]
    ThreadNotFound,
    #[error("account not found")]
    AccountNotFound,
    #[error("provider session id cannot be empty")]
    EmptyProviderSessionId,
    #[error("discard the isolated session checkout before deleting it")]
    CheckoutNotDiscarded,
    #[error("queued prompt is no longer claimed")]
    QueuedTurnNotClaimed,
    #[error("restore can no longer be undone")]
    RestoreUndoGone,
    #[error("restore can only be undone before the session continues")]
    RestoreUndoAfterContinue,
    #[error("Search results expired. Search again.")]
    SearchExpired,
    #[error("Search cursor does not match this query.")]
    SearchCursorMismatch,
    #[error("Search result identity key is invalid.")]
    SearchKeyInvalid,
    #[error("cleanup requires a valid date")]
    InvalidCleanupDate,
    #[error("The store closed before deleted chats were removed.")]
    ClosedDuringDelete,
    #[error("the store is closed")]
    Closed,
    #[error("credential \"{0}\" was not found in the OS credential store")]
    CredentialNotFound(String),
    #[error("could not write credential \"{0}\" to the OS credential store")]
    CredentialWrite(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;
