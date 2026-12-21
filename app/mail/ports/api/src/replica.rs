use mail_kernel::Error;

/// One configured failure domain. Payload writes use conditional creation.
/// The adapter enforces encryption and limits the number of bytes read from storage.
pub trait ObjectReplica: Send + Sync {
    fn region(&self) -> &str;
    fn endpoint(&self) -> &str;
    fn create(&self, key: &str, bytes: &[u8]) -> Result<(), Error>;
    /// Replace the payload (even if absent) with a durable, unreadable marker.
    /// Later and in-flight creates cannot replace it. Repeated retirement is safe.
    fn retire(&self, key: &str) -> Result<(), Error>;
    fn read(&self, key: &str, size: usize) -> Result<Vec<u8>, Error>;
}
