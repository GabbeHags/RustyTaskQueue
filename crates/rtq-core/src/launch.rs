//! Starting what the user named: a task, or its estimator. One place,
//! so that what names a program in one names the same one in the other.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::platform;

/// `command` is a program and its arguments, or with `shell` one line for the
/// shell. It runs in `cwd` with `env`, and relative paths, the program's too,
/// are from there. The caller says where the output goes.
pub(crate) fn command(
    command: &[String],
    shell: bool,
    cwd: &Path,
    env: Option<&BTreeMap<String, String>>,
) -> Result<Command> {
    let first = command.first().context("the command is empty")?;
    let mut built = if shell {
        platform::shell_command(&command.join(" "))
    } else {
        // Looked up in the submitter's PATH. This also finds `npm.cmd` and other
        // scripts, which plain process creation on Windows does not.
        let search = env.and_then(search_path);
        let program = which::which_in(first, search, cwd)
            .with_context(|| format!("cannot find the program '{first}'"))?;
        let mut built = Command::new(program);
        built.args(&command[1..]);
        built
    };
    built.current_dir(cwd).stdin(Stdio::null());
    if let Some(env) = env {
        built.env_clear().envs(env);
    }
    Ok(built)
}

/// The `PATH` of these variables, where programs are looked up.
pub(crate) fn search_path(env: &BTreeMap<String, String>) -> Option<&str> {
    env.iter()
        .find(|(name, _)| platform::same_name(name, "PATH"))
        .map(|(_, value)| value.as_str())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::search_path;

    #[test]
    fn programs_are_looked_up_in_the_path_of_the_variables() {
        let env = |name: &str| {
            BTreeMap::from([
                ("HOME".to_string(), "home".to_string()),
                (name.to_string(), "some folders".to_string()),
            ])
        };
        assert_eq!(search_path(&env("PATH")), Some("some folders"));
        // Only Windows takes `Path` for the same variable.
        let windows_only = cfg!(windows).then_some("some folders");
        assert_eq!(search_path(&env("Path")), windows_only);
        assert_eq!(search_path(&env("OTHER")), None);
    }
}

#[cfg(test)]
mod properties {
    use std::collections::BTreeMap;
    use std::path::{MAIN_SEPARATOR, Path, PathBuf};

    use proptest::prelude::*;
    use proptest::sample::select;

    use crate::model::Spec;
    use crate::{client, daemon, platform};

    /// How the user can say what to run.
    #[derive(Clone, Copy, Debug)]
    enum Way {
        /// A name without a folder, found on `PATH`.
        OnPath,
        Relative,
        Absolute,
        Missing,
    }

    fn way() -> impl Strategy<Value = Way> {
        select(vec![
            Way::OnPath,
            Way::Relative,
            Way::Absolute,
            Way::Missing,
        ])
    }

    /// Writes a script that prints the variable `MARK`, and returns its path as
    /// the system wants it. Without `extension`, Windows has to find it.
    fn script(folder: &Path, extension: bool) -> PathBuf {
        std::fs::create_dir_all(folder).unwrap();
        if cfg!(windows) {
            let path = folder.join("say.cmd");
            std::fs::write(&path, "@echo off\r\necho %MARK%\r\n").unwrap();
            return if extension { path } else { folder.join("say") };
        }
        let path = folder.join("say");
        // Written by another process: one that another test forks meanwhile
        // would hold the file open, and then it cannot be run.
        let status = std::process::Command::new("sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\necho \"$MARK\"\\n' > \"$0\" && chmod +x \"$0\"",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    /// What the task printed, when it ran and succeeded.
    fn as_task(spec: &Spec, log: &Path) -> Option<u64> {
        let (mut child, _tree) = daemon::start(spec, log).ok()?;
        let status = child.wait().unwrap();
        let printed = std::fs::read_to_string(log).unwrap();
        status.success().then(|| printed.trim().parse().unwrap())
    }

    proptest! {
        // Each case starts two processes.
        #![proptest_config(ProptestConfig::with_cases(32))]

        #[test]
        fn a_line_means_the_same_to_a_task_and_to_an_estimator(
            way in way(),
            extension in any::<bool>(),
            folder in "[a-z]{1,8}( [a-z]{1,8})?",
            mark in 0..1_000_000u64,
        ) {
            let root = std::env::temp_dir()
                .join(format!("rtq-test-launch-{}", std::process::id()));
            let cwd = root.join(&folder);
            let _ = std::fs::remove_dir_all(&root);
            let path = script(&cwd.join("bin"), extension);
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            let relative = format!("bin{MAIN_SEPARATOR}{name}");
            let line = match way {
                Way::OnPath => name,
                Way::Relative => relative,
                Way::Absolute => format!("\"{}\"", path.display()),
                Way::Missing => format!("bin{MAIN_SEPARATOR}none"),
            };

            let mut env: BTreeMap<String, String> = std::env::vars().collect();
            let old = env.keys().find(|k| platform::same_name(k, "PATH")).unwrap().clone();
            let search = std::env::join_paths(
                std::iter::once(cwd.join("bin")).chain(std::env::split_paths(&env[&old])),
            )
            .unwrap();
            env.insert(old, search.into_string().unwrap());
            env.insert("MARK".into(), mark.to_string());

            let spec = Spec {
                command: vec![line.clone()],
                shell: true,
                cwd: cwd.display().to_string(),
                estimator_shell: Some(line),
                env: Some(env),
                ..Spec::default()
            };
            let mut asked = spec.clone();
            client::ask_estimator(&mut asked);
            let ran = as_task(&spec, &root.join("log"));
            let _ = std::fs::remove_dir_all(&root);

            let expected = (!matches!(way, Way::Missing)).then_some(mark);
            prop_assert_eq!(ran, expected, "as the task");
            prop_assert_eq!(asked.estimator_secs, expected, "as the estimator");
        }
    }
}
