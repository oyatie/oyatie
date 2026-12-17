use mail_kernel::Error;

/// One configured failure domain. Writes are conditional creates, never overwrites.
/// The adapter enforces encryption and limits the number of bytes read from storage.
pub trait ObjectReplica: Send + Sync {
    fn region(&self) -> &str;
    fn endpoint(&self) -> &str;
    fn create(&self, key: &str, bytes: &[u8]) -> Result<(), Error>;
    fn delete(&self, key: &str) -> Result<(), Error>;
    fn read(&self, key: &str, size: usize) -> Result<Vec<u8>, Error>;
}
