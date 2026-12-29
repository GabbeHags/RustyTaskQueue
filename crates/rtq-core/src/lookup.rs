//! Which file of one kind a task takes, such as an env file. Only one is used.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The file that was chosen, and what is in it.
#[derive(Debug, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub text: String,
}

/// What is kept of such a file with a task, to be read in its view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCopy {
    pub path: String,
    pub text: String,
}

/// Chooses a file and reads it:
///
/// 1. `given`, a path typed by the person, relative to where they are;
/// 2. else the first file called `name` in `folder` or a folder above it;
/// 3. else `setting`, the path in rtq's settings, unless that is empty.
///
/// A file that is chosen but cannot be read is an error: going on without it, or
/// with another one, would run the task differently from what was meant.
pub fn find(
    given: Option<&Path>,
    folder: &Path,
    name: &str,
    setting: &str,
) -> Result<Option<Found>> {
    let path = match given {
        Some(path) => std::path::absolute(path)
            .with_context(|| format!("cannot use the file {}", path.display()))?,
        None => match search(folder, name)? {
            Some(path) => path,
            None if setting.is_empty() => return Ok(None),
            None => {
                let path = PathBuf::from(setting);
                // It would otherwise depend on where each task is added from.
                if !path.is_absolute() {
                    bail!("the settings name {setting}, which is not a full path");
                }
                path
            }
        },
    };
    let text =
        fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(Some(Found { path, text }))
}

/// The first `name` from `folder` upwards, also one that turns out to be
/// unreadable.
fn search(folder: &Path, name: &str) -> Result<Option<PathBuf>> {
    // Linux keeps `..` in an absolute path, so the folders above it would not be
    // the ones that are really above.
    let resolved;
    let folder = if folder.components().any(|c| c == Component::ParentDir) {
        resolved = fs::canonicalize(folder)
            .with_context(|| format!("cannot find the folder {}", folder.display()))?;
        &resolved
    } else {
        folder
    };
    for dir in folder.ancestors() {
        let path = dir.join(name);
        // Not `metadata`: a link that leads nowhere is still a file that was put
        // here, and must not be passed over.
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(Some(path)),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name that no folder above the temporary one can happen to have.
    const NAME: &str = ".rtq-lookup-test";

    #[test]
    fn a_given_file_comes_before_a_found_one_and_that_before_the_setting() {
        let root = std::env::temp_dir().join(format!("rtq-lookup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let deep = root.join("a/b");
        fs::create_dir_all(&deep).unwrap();
        for file in ["given", "set"] {
            fs::write(root.join(file), file).unwrap();
        }
        let given = root.join("given");
        let set = root.join("set").display().to_string();
        let text = |given: Option<&Path>, setting: &str| {
            find(given, &deep, NAME, setting).map(|found| found.map(|f| f.text))
        };

        assert_eq!(text(None, "").unwrap(), None);
        assert_eq!(text(None, &set).unwrap().as_deref(), Some("set"));
        // The nearest one wins, and they are not merged.
        fs::write(root.join(NAME), "above").unwrap();
        assert_eq!(text(None, &set).unwrap().as_deref(), Some("above"));
        fs::write(root.join("a").join(NAME), "nearer").unwrap();
        assert_eq!(text(None, &set).unwrap().as_deref(), Some("nearer"));
        assert_eq!(text(Some(&given), &set).unwrap().as_deref(), Some("given"));
        let through_parent = find(None, &deep.join(".."), NAME, "").unwrap().unwrap();
        assert_eq!(through_parent.text, "nearer");

        // A chosen file that cannot be read does not give way to the next one.
        assert!(text(Some(&root.join("missing")), &set).is_err());
        fs::create_dir(deep.join(NAME)).unwrap();
        assert!(text(None, &set).is_err());
        fs::remove_dir(deep.join(NAME)).unwrap();
        fs::remove_file(root.join("a").join(NAME)).unwrap();
        fs::remove_file(root.join(NAME)).unwrap();
        assert!(text(None, "relative").is_err());
        assert!(text(None, &root.join("missing").display().to_string()).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_folder_without_parent_steps_is_searched_as_it_was_given() {
        let root = std::env::temp_dir().join(format!("rtq-lookup-gone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(NAME), "above").unwrap();

        // It is not resolved, so it need not exist.
        let found = find(None, &root.join("gone"), NAME, "").unwrap().unwrap();
        assert_eq!(found.path, root.join(NAME));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_looked_for_is_an_error() {
        // No system can look for a name with a zero byte in it.
        let error = find(None, &std::env::temp_dir(), "rtq\0lookup", "").unwrap_err();
        assert!(error.to_string().starts_with("cannot read "), "{error}");
    }
}
