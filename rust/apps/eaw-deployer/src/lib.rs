//! EaW Localisation Hub native SSH/SFTP Server Deployer (`apps/deployer`).

#![forbid(unsafe_code)]

pub mod actions;
pub mod deployment_core;
pub mod ssh_client;
#[cfg(windows)]
pub mod ui_server;
