//! GRAIL native host library: local Git ingestion, temporal index persistence
//! and query helpers built on the I/O-free `grail-core` crate.

#![forbid(unsafe_code)]

pub mod gfy;
pub mod git;
pub mod hash;
pub mod json;
pub mod manifest;
pub mod store;
pub mod time;
pub mod viewer;
