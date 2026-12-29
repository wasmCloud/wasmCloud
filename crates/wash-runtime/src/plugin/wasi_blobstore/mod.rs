mod filesystem;
pub(crate) mod in_memory;
#[cfg(feature = "wasm_component_model_implements")]
pub(crate) mod multiplexed;
#[cfg(feature = "wasm_component_model_implements")]
pub(crate) mod multiplexed_async;
pub(crate) mod nats;

pub use filesystem::FilesystemBlobstore;
pub use in_memory::InMemoryBlobstore;
#[cfg(feature = "wasm_component_model_implements")]
pub use multiplexed::{
    BlobBackend, BlobBackendError, BlobId, BlobProvider, ContainerInfo, FilesystemBackend,
    FilesystemProvider, InMemoryBackend, InMemoryProvider, MultiplexedBlobstore, NatsBlobBackend,
    NatsBlobProvider, ObjectInfo, S3BlobBackend, S3BlobProvider,
};
#[cfg(feature = "wasm_component_model_implements")]
pub use multiplexed_async::MultiplexedAsyncBlobstore;
pub use nats::{NatsBlobstore, PLUGIN_BLOBSTORE_ID};

/// Clamp a `[start, end]` (inclusive) request to the half-open slice bounds of a
/// buffer of length `len`.
fn clamp_range(start: u64, end: u64, len: usize) -> std::ops::Range<usize> {
    let len = len as u64;
    let start = start.min(len);
    let end_excl = end.saturating_add(1).min(len);
    (start as usize)..(end_excl.max(start) as usize)
}
