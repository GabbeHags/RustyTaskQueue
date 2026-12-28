use std::process::Command;

/// Opens the address that is added as its last argument in the default browser.
pub(crate) fn url_opener() -> Command {
    Command::new("xdg-open")
}
