use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

use crate::script::Dialect;

/// What separates the folders of a list such as `PATH`.
pub(crate) const PATH_LIST_SEPARATOR: char = ';';

/// The language of a `--shell` line.
pub(crate) const SHELL_DIALECT: Dialect = Dialect::Cmd;

/// Runs a `--shell` line.
pub(crate) fn shell_command(line: &str) -> Command {
    let mut command = Command::new("cmd.exe");
    command.raw_arg(format!("/d /s /c \"{line}\""));
    command
}

/// Opens the address that is added as its last argument in the default browser.
pub(crate) fn url_opener() -> Command {
    let mut command = Command::new("rundll32.exe");
    command.arg("url.dll,FileProtocolHandler");
    command
}

/// Whether two names are of the same variable. Windows does not tell upper and
/// lower case apart in these.
pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// A variable name as names are told apart, to look them up by.
pub(crate) fn name_key(name: &str) -> String {
    name.to_uppercase()
}

/// A path as paths are told apart.
pub(crate) fn path_key(path: String) -> String {
    path.to_lowercase()
}

/// Whether two parts of a path name one folder or file, where Windows may have
/// written one of them in its short form, such as `RUNNER~1` for `runneradmin`.
pub(crate) fn same_folder_name(a: &str, b: &str) -> bool {
    let short = |short: &str, long: &str| {
        short.split_once('~').is_some_and(|(start, rest)| {
            rest.starts_with(|c: char| c.is_ascii_digit()) && long.starts_with(start)
        })
    };
    a == b || short(a, b) || short(b, a)
}

/// A line of a script written for Windows, with the separators of this system.
pub(crate) fn with_native_separators(line: &str) -> String {
    line.to_string()
}

/// Keeps other users out of a folder. The home folder, where the queue is by
/// default, is already closed to them.
pub(crate) fn keep_private(_folder: &Path) -> io::Result<()> {
    Ok(())
}

/// Lets a downloaded file be run, which needs nothing here: its name does that.
pub(crate) fn make_executable(_file: &Path) -> io::Result<()> {
    Ok(())
}
