//! Shared domain logic for EaW Localisation Hub.
//!
//! Pure Rust implementation (`#![forbid(unsafe_code)]`) of the localisation
//! parsers, 3-way merge engine, wire patch codec, protocol schema validation,
//! document permission checks, AI proofreading validation, and UI localisation
//! shared across Agent and (future) Server.

pub mod ai_localisation;
pub mod backup_crypto;
pub mod constants;
pub mod localisation;
pub mod merge;
pub mod permissions;
pub mod protocol;
pub mod text;
pub mod ui_language;
