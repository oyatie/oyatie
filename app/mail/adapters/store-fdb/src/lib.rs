//! FoundationDB store adapter for the mail product.
//!
//! Two builds share this crate:
//!
//! * the default build links no native library and compiles to a refusing
//!   shim — [`FdbStore::open`] returns [`mail_kernel::Error::Unavailable`];
//! * `--features fdb` compiles the hand-written `libfdb_c` binding under
//!   [`ffi`] and the constructor connects.
//!
//! `unsafe` is denied crate-wide and allowed only inside `ffi/`, the sole
//! place a raw `libfdb_c` pointer is visible. The [`key`] encoder is plain
//! Rust and compiled in both builds, so its tests run under the workspace
//! verdict even when the native library is absent.
#![deny(unsafe_code)]

mod blob;
mod cluster;
#[inline]
fn mapped() {
    #[cfg(test)]
    mail_sqlite_store::contract::count_row();
}
mod change_feed;
mod content;
mod delivery;
mod envelope;
mod feed;
#[cfg(feature = "fdb")]
#[allow(unsafe_code)]
pub mod ffi;
pub mod key;
mod lease;
#[cfg(feature = "fdb")]
mod live;
#[cfg(all(test, feature = "fdb"))]
#[path = "tests.rs"]
mod live_contract;
mod metadata;
mod mutation;
mod operator;
mod outbound;
mod query;
mod queue;
mod s3;
mod store;
mod submission;
mod submission_page;
#[cfg(all(test, not(feature = "fdb")))]
mod tests;
mod threading;
mod transaction;

pub use s3::S3Region;
pub use store::{FdbConfig, FdbStore, UNAVAILABLE_REASON};
