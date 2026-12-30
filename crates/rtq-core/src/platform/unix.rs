use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use crate::script::Dialect;

#[cfg(not(target_os = "macos"))]
mod freedesktop;
#[cfg(not(target_os = "macos"))]
use freedesktop as desktop;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as desktop;

pub(crate) use desktop::url_opener;

/// What separates the folders of a list such as `PATH`.
pub(crate) const PATH_LIST_SEPARATOR: char = ':';

/// The language of a `--shell` line.
pub(crate) const SHELL_DIALECT: Dialect = Dialect::Sh;

/// Runs a `--shell` line.
pub(crate) fn shell_command(line: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", line]);
    command
}

/// Whether two names are of the same variable.
pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a == b
}

/// A variable name as names are told apart, to look them up by.
pub(crate) fn name_key(name: &str) -> String {
    name.to_string()
}

/// A path as paths are told apart.
pub(crate) fn path_key(path: String) -> String {
    path
}

/// Whether two parts of a path name one folder or file.
pub(crate) fn same_folder_name(a: &str, b: &str) -> bool {
    a == b
}

/// A line of a script written for Windows, with the separators of this system.
pub(crate) fn with_native_separators(line: &str) -> String {
    line.replace('\\', "/")
}

/// Lets a downloaded file be run.
pub(crate) fn make_executable(file: &Path) -> io::Result<()> {
    fs::set_permissions(file, fs::Permissions::from_mode(0o755))
}

/// Keeps other users out of a folder.
pub(crate) fn keep_private(folder: &Path) -> io::Result<()> {
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests;
