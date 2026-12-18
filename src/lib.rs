//! A web console for the DG-LAB Coyote 3.0, driven over the DG-LAB app's V4 socket protocol.
//!
//! The design is in `docs/DESIGN.md` and the research behind it in `docs/RESEARCH.md`.

pub mod buttons;
pub mod config;
pub mod controller;
pub mod engine;
pub mod hold;
pub mod logging;
pub mod model;
pub mod net;
pub mod pawprint;
pub mod protocol;
pub mod pulse2;
pub mod qr;
pub mod relay;
pub mod remote;
pub mod sim;
pub mod store;
pub mod wave;
pub mod web;
