//! Error type for the persistence layer.

use thiserror::Error;

/// Errors returned by `lighthouse-db` operations.
#[derive(Debug, Error)]
pub enum DbError {
    /// An underlying SQLite error (constraint violations included, e.g.
    /// inserting a favorite for a media item that doesn't exist).
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A domain value failed validation before it reached the database.
    #[error(transparent)]
    Validation(#[from] lighthouse_core::ValidationError),

    /// The database was written by a newer build of the app.
    #[error("database schema version {found} is newer than supported version {supported}")]
    UnsupportedSchemaVersion {
        /// Version found in the database file.
        found: i64,
        /// Highest version this build can handle.
        supported: i64,
    },

    /// A stored row could not be interpreted (corrupt JSON, bad UUID, …).
    #[error("invalid stored data: {0}")]
    InvalidData(String),

    /// Filesystem error while opening the database file.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON encoding/decoding error for `*_json` columns.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Convenience alias for database results.
pub type Result<T> = std::result::Result<T, DbError>;
