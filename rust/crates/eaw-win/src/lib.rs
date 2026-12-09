#![cfg(windows)]

pub mod credentials;
mod local_data;
mod tcp;

pub use local_data::{UiLanguage, local_data_dir};
pub use tcp::owns_loopback_listener;
