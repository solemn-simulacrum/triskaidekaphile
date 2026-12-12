//! triskaidekaphile: a build scheduler in front of a real Nix store.
//!
//! The pipeline is `store` (read the closure) -> `plan` (classify against
//! one store) -> `cost` (estimate each job) -> `sched` (admit and order) ->
//! `drive` (decide, against a world) -> `run` (the real world: the executors
//! over `worker`). ARCHITECTURE.md is the map.

pub mod cost;
pub mod drive;
pub mod executor;
pub mod fleet;
pub mod history;
pub mod load;
pub mod machines;
pub mod place;
pub mod plan;
pub mod prefetch;
pub mod record;
pub mod run;
pub mod sched;
pub mod scratch;
pub mod sim;
pub mod stage;
pub mod store;
pub mod stream;
pub mod telemetry;
pub mod tui;
pub mod worker;
