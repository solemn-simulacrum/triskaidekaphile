//! The replay simulator (`docs/research/simulator.md`): recorded bench
//! sets replayed against a modelled pool on a virtual clock, first with
//! every decision forced (the executor model alone), then with the real
//! decisions (`crate::drive`) making them.

pub mod cli;
pub mod closed;
pub mod gates;
pub mod model;
pub mod nix;
pub mod open;
pub mod set;
pub mod truth;
pub mod world;
