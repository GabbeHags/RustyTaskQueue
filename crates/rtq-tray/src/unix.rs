use rtq_core::daemon::Daemon;

/// There is no tray icon outside Windows yet; `rtq stop` ends rtq.
pub fn run(_daemon: &Daemon, _web_port: u16) {}
