//! `rtq update`: builds the new program while the queue runs, then stops rtq,
//! puts the new program in place of the installed one and starts it.
//!
//! All that can fail for everyday reasons comes before rtq is asked to stop, and
//! what fails after that leaves the old program in place.
//!
//! The new program is first started on a copy of the queue, before it takes the
//! old one's place, so that an update that is cut off leaves a program that
//! works. Its first start on the queue itself is watched too, with the old
//! program kept to go back to. Neither runs a task or changes a file of the queue
//! before it is confirmed.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::client::{self, Stopped};
use crate::store::Store;
use crate::update;

/// What an update takes from outside: the code, the build and the background
/// process. Tests stand in for it, so that they need no network.
pub trait System {
    /// The commit the new program would be built from, if that can be told
    /// without building it.
    fn head(&self) -> Option<String>;

    /// Builds the new program somewhere under `folder`, and says where.
    fn build(&self, folder: &Path) -> Result<PathBuf>;

    /// The version that a program says it is. This also shows that it runs.
    fn version(&self, program: &Path) -> Result<String> {
        let output = Command::new(program)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot run {}", program.display()))?;
        let said = String::from_utf8_lossy(&output.stdout);
        match said.trim().strip_prefix("rtq ") {
            Some(version) if output.status.success() => Ok(version.to_string()),
            _ => bail!("{} does not run as rtq", program.display()),
        }
    }

    fn running(&self, store: &Store) -> bool {
        client::is_running(store)
    }

    /// Stops rtq once its running task has ended.
    fn stop(&self, store: &Store, waiting: &mut dyn FnMut(&[u64])) -> Result<Stopped> {
        client::stop(store, false, false, waiting)
    }

    /// Starts the background process of a new program for the first time, and
    /// checks that it answers as `version`. It runs nothing until the record of
    /// the update is removed. It is left running only with `keep`.
    fn first_start(&self, store: &Store, program: &Path, version: &str, keep: bool) -> Result<()> {
        // A trial is nothing the user is to see.
        let hidden: &[(&str, &str)] = if keep { &[] } else { &[("RTQ_NO_TRAY", "1")] };
        let limit = client::FIRST_ANSWER;
        let mut child = client::start_unconfirmed(store, program, version, hidden, limit)?;
        client::end_unless(&mut child, keep);
        Ok(())
    }

    /// Starts the background process of `program`, unless one runs.
    fn start(&self, store: &Store, program: &Path) -> Result<()> {
        client::ensure_daemon_of(store, program).map(drop)
    }
}

/// Code of the repository, built with cargo straight from it.
pub struct Source {
    cargo: OsString,
    repository: String,
    /// The tag of a release; without one, the newest code on `main`.
    release: Option<String>,
}

impl Source {
    pub fn main() -> Source {
        Source {
            // Set by cargo and rustup for what they run; else found on PATH.
            cargo: std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
            repository: env!("CARGO_PKG_REPOSITORY").to_string(),
            release: None,
        }
    }

    pub fn release(tag: &str) -> Source {
        Source {
            release: Some(tag.to_string()),
            ..Source::main()
        }
    }
}

impl System for Source {
    fn head(&self) -> Option<String> {
        let refs = match &self.release {
            None => vec!["refs/heads/main".to_string()],
            // An annotated tag is an object of its own, and `^{}` names the
            // commit that it is on.
            Some(tag) => vec![format!("refs/tags/{tag}"), format!("refs/tags/{tag}^{{}}")],
        };
        let output = Command::new("git")
            .args(["ls-remote", &self.repository])
            .args(refs)
            // A question for a password would never be answered.
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let said = String::from_utf8(output.stdout).ok()?;
        output.status.success().then(|| commit(&said))?
    }

    fn build(&self, folder: &Path) -> Result<PathBuf> {
        let status = Command::new(&self.cargo)
            .args(["install", "--git", &self.repository])
            .args(match &self.release {
                None => ["--branch", "main"],
                Some(tag) => ["--tag", tag],
            })
            .args(["--locked", "--force", "--root"])
            .arg(folder)
            .arg("rtq")
            // Not the caller's folder, which may choose another toolchain.
            .current_dir(folder)
            .status()
            .context("cannot run cargo, which builds the new version")?;
        if !status.success() {
            bail!("the build failed, so nothing was changed");
        }
        let name = format!("rtq{}", std::env::consts::EXE_SUFFIX);
        Ok(folder.join("bin").join(name))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Updated {
    /// The installed program is built from the commit that was to be built.
    AlreadyNewest,
    /// The program was replaced by one of this version.
    Installed(String),
}

/// Updates the program at `installed`, which says it is `version`, and leaves
/// rtq running. `waiting` is told the tasks that are waited for.
pub fn run(
    system: &dyn System,
    store: &Store,
    installed: &Path,
    version: &str,
    waiting: &mut dyn FnMut(&[u64]),
) -> Result<Updated> {
    let lock = File::create(store.home.join("upgrade.lock"))?;
    if lock.try_lock().is_err() {
        bail!("another `rtq update` is going on");
    }
    if system.head().is_some_and(|head| built_from(version, &head)) {
        // Also ends an update by hand that this one was meant to finish.
        if update::recorded(store) {
            client::end_update(store)?;
        }
        system.start(store, installed)?;
        return Ok(Updated::AlreadyNewest);
    }

    let folder = store.home.join("upgrade");
    std::fs::create_dir_all(&folder)?;
    let built = system.build(&folder)?;
    let new_version = system.version(&built)?;
    // Beside the installed one, so that putting it in place is only a rename,
    // and so that a folder that cannot be written is found out now.
    let staged = beside(installed, "new");
    std::fs::copy(&built, &staged).with_context(|| format!("cannot write {}", staged.display()))?;

    let was_running = system.running(store);
    let was_recorded = update::recorded(store);
    client::begin_update(store)?;
    let new = New {
        system,
        store,
        installed,
        staged: &staged,
        version: &new_version,
    };
    if let Err(e) = new.swap(&folder, waiting) {
        let _ = std::fs::remove_file(&staged);
        // The old program is in place, so things go back to how they were.
        // After a failed first start it is started in any case.
        let failed_start = e.is::<FailedStart>();
        if failed_start || !was_recorded {
            client::end_update(store)?;
            if (failed_start || was_running) && !system.running(store) {
                system.start(store, installed).with_context(|| {
                    format!("{e:#}; the old rtq {version} is back but did not start either")
                })?;
            }
        }
        return Err(match failed_start {
            true => e.context(format!("the update failed, and rtq {version} is back")),
            false => e,
        });
    }
    client::end_update(store)?;
    // Already running, unless the record was found gone too late.
    system
        .start(store, installed)
        .with_context(|| format!("installed rtq {new_version}, but it did not start"))?;
    let _ = std::fs::remove_dir_all(&folder);
    Ok(Updated::Installed(new_version))
}

/// What says that the new program did not start as it should.
#[derive(Debug)]
struct FailedStart(String);

impl std::fmt::Display for FailedStart {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "the new rtq failed to start: {}", self.0)
    }
}

impl std::error::Error for FailedStart {}

/// A built program, on its way into place.
struct New<'a> {
    system: &'a dyn System,
    store: &'a Store,
    installed: &'a Path,
    staged: &'a Path,
    version: &'a str,
}

impl New<'_> {
    /// Stops rtq, puts the new program in place of the installed one and starts
    /// it, not yet confirmed. On an error the old program is in place.
    fn swap(&self, folder: &Path, waiting: &mut dyn FnMut(&[u64])) -> Result<()> {
        if self.system.stop(self.store, waiting)? == Stopped::TakenBack {
            bail!("the stop was taken back, so the update is given up");
        }
        // Those that wait for tasks end, so that none sees rtq come and go. One
        // that stays does not keep the program from being renamed.
        client::wait_for_others(self.store)?;
        let trial = self.store.copy_for_trial(&folder.join("trial"))?;
        client::begin_update(&trial)?;
        let tried = self.first_start(&trial, self.staged, false);
        // It holds what the tasks hold, secrets too.
        let _ = std::fs::remove_dir_all(&trial.home);
        tried?;
        let aside = replace(self.installed, self.staged)?;
        if let Err(e) = self.first_start(self.store, self.installed, true) {
            put_back(self.installed, &aside, self.staged)?;
            return Err(e);
        }
        Ok(())
    }

    fn first_start(&self, store: &Store, program: &Path, keep: bool) -> Result<()> {
        self.system
            .first_start(store, program, self.version, keep)
            .map_err(|e| FailedStart(format!("{e:#}")).into())
    }
}

/// Undoes `replace`: moves the new program to `staged` and the old one from
/// `aside` to where it was.
fn put_back(installed: &Path, aside: &Path, staged: &Path) -> Result<()> {
    std::fs::rename(installed, staged)
        .and_then(|()| std::fs::rename(aside, installed))
        .with_context(|| {
            format!(
                "cannot put the old program back; rename {} to {}",
                aside.display(),
                installed.display()
            )
        })
}

/// Puts `new` where `installed` is, and says where the old one went. A program
/// that runs cannot be written over on Windows, but it can be renamed, so the
/// old one is moved aside.
fn replace(installed: &Path, new: &Path) -> Result<PathBuf> {
    let mut aside = beside(installed, "old");
    // One left by an earlier update may still run.
    if std::fs::remove_file(&aside).is_err() && aside.exists() {
        aside = beside(installed, &format!("old-{}", std::process::id()));
    }
    std::fs::rename(installed, &aside)
        .with_context(|| format!("cannot move {} aside", installed.display()))?;
    if let Err(e) = std::fs::rename(new, installed) {
        std::fs::rename(&aside, installed).with_context(|| {
            format!(
                "cannot put the old program back; rename {} to {}",
                aside.display(),
                installed.display()
            )
        })?;
        return Err(e).context("cannot put the new program in place");
    }
    Ok(aside)
}

/// The path of `program` with `tag` before its extension: `rtq.old.exe`.
fn beside(program: &Path, tag: &str) -> PathBuf {
    let mut name = program.file_stem().unwrap_or_default().to_os_string();
    name.push(format!(".{tag}"));
    if let Some(extension) = program.extension() {
        name.push(".");
        name.push(extension);
    }
    program.with_file_name(name)
}

/// The commit in what `git ls-remote` printed for one branch or tag.
fn commit(listed: &str) -> Option<String> {
    let mut refs = listed.lines().filter_map(|line| line.split_once('\t'));
    let first = refs.next()?;
    // What an annotated tag is on comes after the tag itself.
    let commit = refs
        .find(|(_, name)| name.ends_with("^{}"))
        .unwrap_or(first);
    Some(commit.0.to_string())
}

/// Whether a version such as `0.1.0 (a1b2c3d)` was built from the commit
/// `head`.
fn built_from(version: &str, head: &str) -> bool {
    version
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .is_some_and(|commit| !commit.is_empty() && head.starts_with(commit))
}

/// What the tests here run in place of a program.
#[cfg(test)]
pub(crate) mod scripted {
    use super::*;
    use crate::testing::Folder;

    /// A script that runs `windows` or `unix`.
    pub fn program(folder: &Folder, name: &str, windows: &str, unix: &str) -> PathBuf {
        if cfg!(windows) {
            return folder.write(
                &format!("{name}.cmd"),
                &format!("@echo off\r\n{windows}\r\n"),
            );
        }
        let path = folder.path().join(name);
        // Written by another process: one that this one starts meanwhile would
        // hold the file open for writing, and Linux does not run such a file.
        let mut shell = Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod +x \"$1\"", "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let text = format!("#!/bin/sh\n{unix}\n");
        std::io::Write::write_all(&mut shell.stdin.take().unwrap(), text.as_bytes()).unwrap();
        assert!(shell.wait().unwrap().success());
        path
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::testing::{Folder, time_limit};

    const OLD: &str = "0.1.0 (aaaaaaa)";
    const NEW: &str = "0.1.0 (bbbbbbb)";

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) enum Fails {
        #[default]
        Nothing,
        Build,
        NewProgram,
        Copy,
        Stop,
        TakenBack,
        /// The first start, on a copy of the queue.
        Trial,
        /// The first start on the queue itself.
        Start,
    }

    /// Stands in for the network, the build and the background process.
    #[derive(Default)]
    pub(super) struct Fake {
        pub head: Option<String>,
        pub fails: Fails,
        pub running: Cell<bool>,
        pub built: Cell<bool>,
        /// The program that each first start was asked for, and whether it
        /// was to stay.
        pub tried: RefCell<Vec<(String, bool)>>,
        /// The program that each start was asked for, as it was then.
        pub started: RefCell<Vec<String>>,
    }

    impl System for Fake {
        fn head(&self) -> Option<String> {
            self.head.clone()
        }

        fn build(&self, folder: &Path) -> Result<PathBuf> {
            self.built.set(true);
            if self.fails == Fails::Build {
                bail!("no build");
            }
            let built = folder.join("built");
            std::fs::write(&built, "new")?;
            Ok(built)
        }

        fn version(&self, _: &Path) -> Result<String> {
            if self.fails == Fails::NewProgram {
                bail!("does not run");
            }
            Ok(NEW.to_string())
        }

        fn running(&self, _: &Store) -> bool {
            self.running.get()
        }

        fn stop(&self, store: &Store, _: &mut dyn FnMut(&[u64])) -> Result<Stopped> {
            // Nothing may start rtq once it is asked to stop.
            assert!(update::recorded(store));
            match self.fails {
                Fails::Stop => bail!("cannot stop"),
                Fails::TakenBack => Ok(Stopped::TakenBack),
                _ => {
                    self.running.set(false);
                    Ok(Stopped::Stopped)
                }
            }
        }

        fn first_start(&self, store: &Store, program: &Path, v: &str, keep: bool) -> Result<()> {
            // What it starts on is on record, so that it is held.
            assert!(update::recorded(store));
            assert_eq!(v, NEW);
            let program = std::fs::read_to_string(program)?;
            self.tried.borrow_mut().push((program, keep));
            if self.fails == if keep { Fails::Start } else { Fails::Trial } {
                bail!("does not start");
            }
            if keep {
                self.running.set(true);
            }
            Ok(())
        }

        fn start(&self, store: &Store, program: &Path) -> Result<()> {
            assert!(!update::recorded(store));
            let program = std::fs::read_to_string(program)?;
            self.started.borrow_mut().push(program);
            self.running.set(true);
            Ok(())
        }
    }

    /// A queue, and an installed program that holds `old`.
    pub(super) fn installed() -> (Folder, Store, PathBuf) {
        let folder = Folder::new();
        let store = Store {
            home: folder.path().to_path_buf(),
        };
        let program = folder.write("bin/rtq.exe", "old");
        (folder, store, program)
    }

    pub(super) fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn updated(system: &Fake, store: &Store, program: &Path) -> Result<Updated> {
        run(system, store, program, OLD, &mut |_| ())
    }

    #[test]
    fn the_new_program_takes_the_place_of_the_old_one_and_is_started() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        // Left by the update before this one.
        std::fs::write(program.with_file_name("rtq.old.exe"), "older").unwrap();
        let system = Fake::default();
        system.running.set(true);
        let done = updated(&system, &store, &program).unwrap();
        assert_eq!(done, Updated::Installed(NEW.to_string()));
        assert_eq!(read(&program), "new");
        assert_eq!(read(&program.with_file_name("rtq.old.exe")), "old");
        assert!(!program.with_file_name("rtq.new.exe").exists());
        assert!(!store.home.join("upgrade").exists());
        assert!(!update::recorded(&store));
        let tried = [("new".to_string(), false), ("new".to_string(), true)];
        assert_eq!(*system.tried.borrow(), tried);
        assert_eq!(*system.started.borrow(), ["new"]);
    }

    #[test]
    fn a_program_at_the_newest_commit_is_only_started() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        client::begin_update(&store).unwrap();
        let system = Fake {
            head: Some("aaaaaaa0123".into()),
            ..Fake::default()
        };
        let done = updated(&system, &store, &program).unwrap();
        assert_eq!(done, Updated::AlreadyNewest);
        assert!(!system.built.get());
        assert!(!update::recorded(&store));
        assert_eq!(*system.started.borrow(), ["old"]);
    }

    #[test]
    fn what_fails_before_the_stop_changes_nothing() {
        let _limit = time_limit();
        for fails in [Fails::Build, Fails::NewProgram, Fails::Copy] {
            let (_folder, store, program) = installed();
            if fails == Fails::Copy {
                std::fs::create_dir(program.with_file_name("rtq.new.exe")).unwrap();
            }
            let system = Fake {
                fails,
                ..Fake::default()
            };
            system.running.set(true);
            assert!(updated(&system, &store, &program).is_err(), "{fails:?}");
            assert_eq!(read(&program), "old");
            assert!(system.running.get() && system.started.borrow().is_empty());
            assert!(!update::recorded(&store));
        }
    }

    #[test]
    fn what_fails_after_the_stop_leaves_the_old_program_running() {
        let _limit = time_limit();
        for fails in [Fails::Stop, Fails::TakenBack] {
            let (_folder, store, program) = installed();
            let system = Fake {
                fails,
                ..Fake::default()
            };
            system.running.set(true);
            assert!(updated(&system, &store, &program).is_err(), "{fails:?}");
            assert_eq!(read(&program), "old");
            assert!(!program.with_file_name("rtq.new.exe").exists());
            assert!(!update::recorded(&store));
            // It never stopped, so there is nothing to start.
            assert!(system.running.get() && system.started.borrow().is_empty());
        }
    }

    #[test]
    fn a_failed_update_leaves_an_update_by_hand_standing() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        client::begin_update(&store).unwrap();
        let system = Fake {
            fails: Fails::Stop,
            ..Fake::default()
        };
        assert!(updated(&system, &store, &program).is_err());
        assert!(update::recorded(&store));
        assert!(system.started.borrow().is_empty());
    }

    #[test]
    fn a_new_program_that_does_not_start_is_replaced_by_the_old_one() {
        let _limit = time_limit();
        for fails in [Fails::Trial, Fails::Start] {
            // Also when rtq was stopped by hand: a failed start ends that too.
            for (running, by_hand) in [(true, false), (false, false), (false, true)] {
                let (_folder, store, program) = installed();
                if by_hand {
                    client::begin_update(&store).unwrap();
                }
                let system = Fake {
                    fails,
                    ..Fake::default()
                };
                system.running.set(running);
                let e = updated(&system, &store, &program).unwrap_err();
                let said = format!("{e:#}");
                let wanted = "the update failed, and rtq 0.1.0 (aaaaaaa) is back: the new rtq \
                              failed to start: does not start";
                assert_eq!(said, wanted);
                assert_eq!(read(&program), "old");
                assert!(!program.with_file_name("rtq.new.exe").exists());
                assert!(!program.with_file_name("rtq.old.exe").exists());
                assert!(!store.home.join("upgrade/trial").exists());
                assert!(!update::recorded(&store));
                assert_eq!(*system.started.borrow(), ["old"]);
                // A program that fails its trial never takes the old one's place.
                assert_eq!(
                    system.tried.borrow().len(),
                    1 + usize::from(fails == Fails::Start)
                );
            }
        }
    }

    /// Builds a script that says it is the new rtq, and ends when started.
    struct Crashes(Folder);

    impl System for Crashes {
        fn head(&self) -> Option<String> {
            None
        }

        fn build(&self, _: &Path) -> Result<PathBuf> {
            let version = format!("echo rtq {NEW}");
            Ok(scripted::program(
                &self.0,
                "built",
                &format!("if \"%1\"==\"--version\" ({version}& exit /b 0)\r\nexit /b 9"),
                &format!("[ \"$1\" = --version ] && {{ echo 'rtq {NEW}'; exit 0; }}\nexit 9"),
            ))
        }

        fn start(&self, _: &Store, _: &Path) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_new_program_that_crashes_on_its_first_start_leaves_the_old_one() {
        let _limit = time_limit();
        let (folder, store, _) = installed();
        let program = scripted::program(&folder, "bin/rtq", "rem old", "# old");
        let old = read(&program);
        let system = Crashes(Folder::new());
        let e = updated_with(&system, &store, &program).unwrap_err();
        let said = format!("{e:#}");
        assert!(said.contains("it ended while starting"), "{said}");
        assert_eq!(read(&program), old);
        assert!(!update::recorded(&store));
    }

    fn updated_with(system: &dyn System, store: &Store, program: &Path) -> Result<Updated> {
        run(system, store, program, OLD, &mut |_| ())
    }

    #[test]
    fn an_old_program_that_cannot_be_put_back_is_said() {
        let (folder, _, program) = installed();
        let aside = folder.path().join("none");
        let staged = program.with_file_name("rtq.new.exe");
        let e = put_back(&program, &aside, &staged).unwrap_err();
        assert!(
            e.to_string().starts_with("cannot put the old program back"),
            "{e}"
        );
    }

    #[test]
    fn only_one_update_goes_on_at_a_time() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        let lock = File::create(store.home.join("upgrade.lock")).unwrap();
        lock.try_lock().unwrap();
        let system = Fake::default();
        assert!(updated(&system, &store, &program).is_err());
        assert!(!system.built.get());
    }

    #[test]
    fn the_old_program_is_put_back_when_the_new_one_cannot_take_its_place() {
        let (_folder, _, program) = installed();
        let missing = program.with_file_name("missing");
        assert!(replace(&program, &missing).is_err());
        assert_eq!(read(&program), "old");
        assert!(!program.with_file_name("rtq.old.exe").exists());
    }

    #[test]
    fn the_first_update_moves_the_old_program_to_the_plain_name() {
        let (folder, _, program) = installed();
        let new = folder.write("bin/rtq.new.exe", "new");
        replace(&program, &new).unwrap();
        assert_eq!(read(&program.with_file_name("rtq.old.exe")), "old");
    }

    #[test]
    fn an_old_program_that_cannot_be_removed_is_left() {
        let (folder, _, program) = installed();
        // As one that still runs cannot be, on Windows.
        folder.write("bin/rtq.old.exe/held", "");
        let new = folder.write("bin/rtq.new.exe", "new");
        replace(&program, &new).unwrap();
        assert_eq!(read(&program), "new");
        let aside = beside(&program, &format!("old-{}", std::process::id()));
        assert_eq!(read(&aside), "old");
    }

    #[test]
    fn a_name_is_tagged_before_its_extension() {
        let named = |path: &str, tag| beside(Path::new(path), tag);
        assert_eq!(named("a/rtq.exe", "new"), Path::new("a/rtq.new.exe"));
        assert_eq!(named("a/rtq", "old"), Path::new("a/rtq.old"));
    }

    #[test]
    fn a_version_tells_the_commit_it_was_built_from() {
        assert!(built_from("0.1.0 (a1b2c3d)", "a1b2c3d4e5"));
        assert!(!built_from("0.1.0 (a1b2c3d)", "ffffffffff"));
        assert!(!built_from("0.1.0", "a1b2c3d4e5"));
        assert!(!built_from("0.1.0 ()", "a1b2c3d4e5"));
    }

    #[test]
    fn a_program_says_its_version_only_when_it_runs_as_rtq() {
        let folder = Folder::new();
        let says = |name, windows: &str, unix: &str| {
            let program = scripted::program(&folder, name, windows, unix);
            Fake::default().run_version(&program)
        };
        let version = says("good", "echo rtq 1.2.3 (abc)", "echo 'rtq 1.2.3 (abc)'");
        assert_eq!(version.unwrap(), "1.2.3 (abc)");
        assert!(says("other", "echo cargo 1.0", "echo cargo 1.0").is_err());
        let failing = says(
            "failing",
            "echo rtq 1.2.3\r\nexit /b 1",
            "echo rtq 1.2.3\nexit 1",
        );
        assert!(failing.is_err());
        assert!(
            Fake::default()
                .run_version(&folder.path().join("none"))
                .is_err()
        );
    }

    impl Fake {
        /// The `version` that is not stood in for.
        fn run_version(&self, program: &Path) -> Result<String> {
            struct Real;
            impl System for Real {
                fn head(&self) -> Option<String> {
                    None
                }
                fn build(&self, _: &Path) -> Result<PathBuf> {
                    bail!("not built")
                }
            }
            Real.version(program)
        }
    }

    #[test]
    fn cargo_installs_the_newest_code_on_main_into_the_folder() {
        let folder = Folder::new();
        let into = folder.path().join("into");
        std::fs::create_dir(&into).unwrap();
        let cargo = |name, windows: &str, unix: &str| Source {
            cargo: scripted::program(&folder, name, windows, unix).into(),
            repository: "https://example.invalid/rtq".into(),
            release: None,
        };
        let good = cargo("good", ">asked echo %*", "echo \"$@\" > asked");
        let built = good.build(&into).unwrap();
        let name = format!("rtq{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(built, into.join("bin").join(name));
        // Run from the folder itself, with a root of its own.
        let asked = std::fs::read_to_string(into.join("asked")).unwrap();
        let wanted = "install --git https://example.invalid/rtq --branch main --locked --force \
                      --root ";
        assert!(asked.replace('"', "").starts_with(wanted), "{asked}");
        assert!(asked.trim().replace('"', "").ends_with(" rtq"), "{asked}");
        let release = Source {
            release: Some("v1.2.3".into()),
            ..good
        };
        release.build(&into).unwrap();
        let asked = std::fs::read_to_string(into.join("asked")).unwrap();
        let wanted = "install --git https://example.invalid/rtq --tag v1.2.3 --locked ";
        assert!(asked.replace('"', "").starts_with(wanted), "{asked}");
        assert!(cargo("bad", "exit /b 1", "exit 1").build(&into).is_err());
        let none = Source {
            cargo: folder.path().join("none").into(),
            ..Source::main()
        };
        assert!(none.build(&into).is_err());
    }

    #[test]
    fn the_newest_commit_is_the_one_at_the_head_of_main() {
        let folder = Folder::new();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(folder.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        let repository = |path: &Path| Source {
            repository: path.display().to_string(),
            ..Source::main()
        };
        // No commit yet, so no branch.
        assert_eq!(repository(folder.path()).head(), None);
        git(&["commit", "--quiet", "--allow-empty", "-m", "one"]);
        let head = git(&["rev-parse", "HEAD"]);
        assert_eq!(repository(folder.path()).head(), Some(head.clone()));
        assert_eq!(repository(&folder.path().join("none")).head(), None);

        // A release is at the commit of its tag, whichever kind of tag.
        git(&["tag", "light"]);
        git(&["tag", "--annotate", "--no-sign", "-m", "one", "noted"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "two"]);
        let release = |tag: &str| Source {
            release: Some(tag.to_string()),
            ..repository(folder.path())
        };
        assert_eq!(release("light").head(), Some(head.clone()));
        assert_eq!(release("noted").head(), Some(head));
        assert_eq!(release("none").head(), None);
    }

    #[test]
    fn the_code_comes_from_the_repository_of_this_program() {
        let source = Source::release("v1");
        assert_eq!(source.repository, env!("CARGO_PKG_REPOSITORY"));
        assert_eq!(source.release.as_deref(), Some("v1"));
        assert_eq!(Source::main().release, None);
        assert!(!source.cargo.is_empty());
    }

    #[test]
    fn a_queue_that_is_not_running_has_nothing_to_stop() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        let system = Source::main();
        assert!(!system.running(&store));
        let stopped = system.stop(&store, &mut |_| ()).unwrap();
        assert_eq!(stopped, Stopped::NotRunning);
        // `old` is no program.
        assert!(system.start(&store, &program).is_err());
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;
    use proptest::sample::select;

    use super::tests::{Fails, Fake, installed, read};
    use super::*;

    proptest! {
        /// However a tag is listed, the commit is the one that it is on.
        #[test]
        fn a_listed_tag_gives_the_commit_it_is_on(
            object in "[0-9a-f]{40}",
            on in proptest::option::of("[0-9a-f]{40}"),
            tag in "v[0-9]{1,3}",
        ) {
            let mut listed = format!("{object}\trefs/tags/{tag}\n");
            if let Some(on) = &on {
                listed += &format!("{on}\trefs/tags/{tag}^{{}}\n");
            }
            prop_assert_eq!(commit(&listed), Some(on.unwrap_or(object)));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Whatever fails and however the queue was left, one whole program is
        /// installed, nothing is left over, and the queue is not left blocked
        /// or stopped by the update.
        #[test]
        fn an_update_leaves_a_program_and_a_queue_that_work(
            fails in select(&[
                Fails::Nothing,
                Fails::Build,
                Fails::NewProgram,
                Fails::Stop,
                Fails::TakenBack,
                Fails::Trial,
                Fails::Start,
            ][..]),
            newest: bool,
            running: bool,
            by_hand: bool,
        ) {
            let (_folder, store, program) = installed();
            if by_hand {
                client::begin_update(&store).unwrap();
            }
            let system = Fake {
                head: newest.then(|| "aaaaaaa".into()),
                fails,
                ..Fake::default()
            };
            system.running.set(running);
            let done = run(&system, &store, &program, "0.1.0 (aaaaaaa)", &mut |_| ());

            let replaced = !newest && fails == Fails::Nothing;
            let failed_start = !newest && matches!(fails, Fails::Trial | Fails::Start);
            prop_assert_eq!(read(&program), if replaced { "new" } else { "old" });
            prop_assert!(!program.with_file_name("rtq.new.exe").exists());
            prop_assert_eq!(done.is_ok(), newest || fails == Fails::Nothing);
            // Only an update by hand that this one could not finish stands,
            // unless the new program failed to start.
            let stands = by_hand && done.is_err() && !failed_start;
            prop_assert_eq!(update::recorded(&store), stands);
            if done.is_ok() || failed_start || running {
                prop_assert!(system.running.get());
            }
        }
    }
}
