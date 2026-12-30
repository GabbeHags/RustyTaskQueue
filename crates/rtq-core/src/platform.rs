//! What differs from one system to another. Each system has a file of its own,
//! and both offer what is listed here, so no other code asks which one it runs
//! on. The system calls are in `rtq-sys`.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

pub(crate) use imp::{
    PATH_LIST_SEPARATOR, SHELL_DIALECT, keep_private, make_executable, name_key, path_key,
    same_folder_name, same_name, shell_command, url_opener, with_native_separators,
};
