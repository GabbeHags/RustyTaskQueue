//! Which git worktree and branch a folder belongs to, read straight from the files.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Project {
    /// The top folder of the worktree.
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    /// The git folder that all worktrees of one repository share.
    pub common_dir: Option<PathBuf>,
}

pub fn detect(cwd: &Path) -> Project {
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        let git_dir = if dot_git.is_dir() {
            dot_git
        } else if let Ok(text) = fs::read_to_string(&dot_git) {
            // Linked worktrees and submodules: "gitdir: <path>".
            match text.trim().strip_prefix("gitdir:") {
                Some(path) => dir.join(path.trim()),
                None => continue,
            }
        } else {
            continue;
        };
        let common_dir = match fs::read_to_string(git_dir.join("commondir")) {
            Ok(rel) => git_dir.join(rel.trim()),
            Err(_) => git_dir.clone(),
        };
        let branch = fs::read_to_string(git_dir.join("HEAD")).ok().map(|head| {
            let head = head.trim();
            match head.strip_prefix("ref: refs/heads/") {
                Some(name) => name.to_string(),
                None => head.chars().take(10).collect(),
            }
        });
        return Project {
            worktree: Some(dir.to_path_buf()),
            branch,
            common_dir: Some(fs::canonicalize(&common_dir).unwrap_or(common_dir)),
        };
    }
    Project::default()
}

/// The default history key: the same command in any worktree of one repository
/// gets the same key.
pub fn history_key(project: &Project, cwd: &Path, command: &str) -> String {
    let (repo, folder, command) = match (&project.common_dir, &project.worktree) {
        (Some(common), Some(top)) => (
            common.display().to_string(),
            cwd.strip_prefix(top).unwrap_or(cwd).display().to_string(),
            command.replace(&top.display().to_string(), "."),
        ),
        _ => (
            cwd.display().to_string(),
            String::new(),
            command.to_string(),
        ),
    };
    format!("{repo}|{folder}|{command}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktrees_of_one_repository_share_keys() {
        let root = std::env::temp_dir().join(format!("rtq-project-{}", std::process::id()));
        let main = root.join("main");
        let linked = root.join("linked");
        let linked_git = main.join(".git/worktrees/linked");
        fs::create_dir_all(&linked_git).unwrap();
        fs::create_dir_all(&linked).unwrap();
        fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(linked_git.join("HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        fs::write(linked_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", linked_git.display()),
        )
        .unwrap();

        let a = detect(&main);
        let b = detect(&linked);
        assert_eq!(a.branch.as_deref(), Some("main"));
        assert_eq!(b.branch.as_deref(), Some("feature/x"));
        let command = |top: &Path| format!("cmake --build {}", top.join("build").display());
        assert_eq!(
            history_key(&a, &main, &command(&main)),
            history_key(&b, &linked, &command(&linked))
        );
        fs::remove_dir_all(root).unwrap();
    }
}
