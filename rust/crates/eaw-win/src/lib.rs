#![cfg(windows)]

pub mod credentials;
pub mod file_identity;
pub mod instance_lock;
mod local_data;
mod tcp;

pub use local_data::{UiLanguage, local_data_dir};
pub use tcp::owns_loopback_listener;
