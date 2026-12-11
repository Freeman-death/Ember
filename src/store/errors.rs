//! Store error type (moved verbatim from store.rs, T00 Q5).

#[derive(Debug)]
pub struct SqliteStoreError(pub String);
impl std::fmt::Display for SqliteStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sqlite store: {}", self.0)
    }
}
impl std::error::Error for SqliteStoreError {}
pub(crate) fn err(e: impl std::fmt::Display) -> SqliteStoreError {
    SqliteStoreError(e.to_string())
}
