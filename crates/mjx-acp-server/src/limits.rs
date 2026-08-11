//! Shared transport limits.

/// Largest JSON-RPC text frame accepted from either peer. A hostile or broken
/// peer must not be able to allocate arbitrarily by sending one endless line.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
