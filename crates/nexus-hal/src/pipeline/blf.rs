//! Pure-Rust, zero-`unsafe` Vector Binary Logging Format (`.blf`) reader and writer
//! supporting `LOG_CONTAINER` (uncompressed & zlib-compressed with cross-container `LOBJ`
//! stream reassembly and zip-bomb bounds), Classical CAN (`CAN_MESSAGE` / `CAN_MESSAGE2`),
//! and ISO 11898-1 CAN-FD (`CAN_FD_MESSAGE` / `CAN_FD_MESSAGE_64`).
//!
//! The implementation lives in the platform-independent `nexus-trace` crate (shared with the
//! NexusCANCloud WASM ingestion worker); this module keeps the historical `nexus-hal` paths and
//! `HalError` signatures.

use crate::error::HalError;
use crate::pipeline::replay::{trace_err, CompiledReplayEntry};

pub use nexus_trace::blf::{
    is_blf_bytes, BLF_CONTAINER_CHUNK_SIZE, BLF_FILE_HEADER_SIZE, BLF_FILE_SIGNATURE,
    BLF_OBJECT_SIGNATURE, MAX_CONTAINER_UNCOMPRESSED_BYTES, MAX_TOTAL_UNCOMPRESSED_BYTES,
};

/// Parses a Vector `.blf` byte buffer into origin-normalized [`CompiledReplayEntry`] records.
pub fn parse_blf_bytes(bytes: &[u8]) -> Result<Vec<CompiledReplayEntry>, HalError> {
    nexus_trace::blf::parse_blf_bytes(bytes).map_err(trace_err)
}

/// Encodes [`CompiledReplayEntry`] records into a zlib-compressed Vector `.blf` byte buffer.
pub fn encode_blf_bytes(entries: &[CompiledReplayEntry]) -> Result<Vec<u8>, HalError> {
    nexus_trace::blf::encode_blf_bytes(entries).map_err(trace_err)
}
