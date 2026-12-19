//! Small system-boundary helpers (T00 Q6/Q7): child-process
//! environment policy and unix process signalling. All `unsafe`
//! in the crate is confined to this module tree and documented
//! at each site.

pub mod env;
pub mod process;

pub(crate) mod text;
