//! The queue itself: its files, which task goes next, and the background
//! process that runs them. The command line, the web page and the tray icon are
//! built on this and it knows nothing about them.

/// The version of the program, with the commit it was built from when the
/// sources had git information. Here so that every front end says the same.
pub const VERSION: &str = env!("RTQ_VERSION");

mod calls;
mod chain;
pub mod check;
pub mod client;
pub mod compare;
mod config_version;
pub mod daemon;
pub mod deny;
mod envfile;
mod estimate;
mod estimator;
pub mod events;
pub mod formats;
mod found;
pub mod graph;
mod ipc;
pub mod journal;
mod launch;
pub mod lookup;
pub mod model;
mod platform;
pub mod processes;
pub mod programs;
mod project;
mod queue;
pub mod release;
mod repeat;
pub mod sched;
pub mod script;
mod search;
pub use search::Query;
pub mod store;
#[cfg(test)]
mod testing;
mod update;
pub mod upgrade;
pub mod usage;
pub mod variables;
mod wrappers;
