//! Pawprint support: the wireless button read over Bluetooth. See docs/RESEARCH.md sections 6.14 and 6.16.

pub mod backend;
#[cfg(feature = "bluetooth")]
pub mod ble;
pub mod manager;
pub mod proto;
pub mod rules;
pub mod sim;
pub mod store;
