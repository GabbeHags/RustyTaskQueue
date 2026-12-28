//! The queue itself: its files, which task goes next, and the background
//! process that runs them. The command line, the web page and the tray icon are
//! built on this and it knows nothing about them.

mod calls;
pub mod client;
pub mod daemon;
pub mod deny;
mod envfile;
pub mod events;
pub mod graph;
mod ipc;
pub mod lookup;
pub mod model;
pub mod processes;
mod project;
pub mod sched;
pub mod script;
pub mod store;
pub mod touched;
