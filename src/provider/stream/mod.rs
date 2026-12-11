//! Streaming internals shared by providers: SSE parsing, chunk
//! accumulation, and final assembly (see submodules).

pub mod accumulator;
pub mod assembly;
pub mod sse;
