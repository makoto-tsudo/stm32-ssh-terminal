//! Hardware-independent parts of the STM32H753 SSH terminal.
//!
//! Everything here builds for the host as well as the MCU, so it can be unit
//! tested with `cargo test-core` (an alias in `.cargo/config.toml`).

#![cfg_attr(not(test), no_std)]

pub mod ch9350;
pub mod codec;
pub mod dns;
pub mod jfont;
pub mod keyboard;
pub mod lineedit;
pub mod ncargs;
pub mod netcfg;
pub mod ping;
pub mod render;
pub mod reset;
pub mod serial;
pub mod settings;
pub mod sntp;
pub mod sshargs;
pub mod store;
pub mod vt;
