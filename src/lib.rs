#![forbid(unsafe_code)]

//! Internal library target for `secondchair`.
//!
//! Exposed strictly for the CLI binary and integration tests; `secondchair`
//! does not provide a stable third-party Rust library API until `1.0`.

pub mod cli;
pub mod clock;
pub mod config;
pub mod env;
pub mod error;
pub mod local;
pub mod quota;
pub mod types;
