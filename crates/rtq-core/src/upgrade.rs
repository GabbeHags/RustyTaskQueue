//! `rtq update`: downloads the released program, or builds the newest code, while
//! the queue runs, then stops rtq, puts the new program in place of the
//! installed one and starts it.
//!
//! All that can fail for everyday reasons comes before rtq is asked to stop, and
//! what fails after that leaves the old program in place.
//!
//! The new program is first started on a copy of the queue, before it takes the
//! old one's place, so that an update that is cut off leaves a program that
//! works. Its first start on the queue itself is watched too, with the old
//! program kept to go back to. Neither runs a task or changes a file of the queue
//! before it is confirmed.
//!
//! Each step and how the update ended go to rtq's own log, so that one that
//! went wrong, or was cut off, can be followed afterwards.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::check::{self, Problem, Report};
use crate::client::{self, Stopped};
use crate::journal::Level;
use crate::release::{GitHub, Release};
use crate::store::Store;
use crate::update;

/// What the lines of an update in rtq's own log begin with.
pub(crate) const LOGGED: &str = "update: ";

/// Puts a line about the update in rtq's own log. It may quote versions,
/// commits, task numbers, the program's path and why something failed.
pub fn note(store: &Store, level: Level, message: &str) {
    client::note(store, level, &format!("{LOGGED}{message}"));
}

/// Says in the log that the update did not happen, and why.
pub fn note_failure(store: &Store, version: &str, e: &anyhow::Error) {
    let message = format!("failed, from rtq {version}: {e:#}");
    note(store, Level::Error, &message);
}

/// What an update takes from outside: the new program and the background
/// process. Tests stand in for it, so that they need no network.
pub trait System {
    /// The commit the new program is built from, if that can be told without
    /// getting it.
    fn head(&self) -> Option<String>;

    /// Whether `obtain` downloads a released program rather than building code.
    fn downloads(&self) -> bool;

    /// Downloads or builds the new program somewhere under `folder`, and says
    /// where.
    fn obtain(&self, folder: &Path) -> Result<PathBuf>;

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

    /// What `program` cannot read of the queue in the folder `home`.
    fn check(&self, program: &Path, home: &Path) -> Result<Vec<Problem>> {
        let output = Command::new(program)
            .args(["check", "--json"])
            .env("RTQ_HOME", home)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot run {}", program.display()))?;
        match serde_json::from_slice::<Report>(&output.stdout) {
            // One that fails has to say what is wrong.
            Ok(report) if output.status.success() || !report.problems.is_empty() => {
                Ok(report.problems)
            }
            _ => bail!("the new rtq cannot check the queue ({})", output.status),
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

/// Where the new program comes from: a release, or the code of the repository.
pub struct Source {
    cargo: OsString,
    repository: String,
    /// Without one, the newest code on `main`, built with cargo.
    release: Option<Release>,
    github: GitHub,
}

impl Source {
    pub fn main() -> Source {
        Source {
            // Set by cargo and rustup for what they run; else found on PATH.
            cargo: std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
            repository: env!("CARGO_PKG_REPOSITORY").to_string(),
            release: None,
            github: GitHub::new(),
        }
    }

    pub fn release(release: Release) -> Source {
        Source {
            release: Some(release),
            ..Source::main()
        }
    }
}

impl System for Source {
    fn head(&self) -> Option<String> {
        let name = self.release.as_ref().map_or("main", |r| r.tag.as_str());
        self.github.commit(name).ok()
    }

    fn downloads(&self) -> bool {
        self.release.is_some()
    }

    fn obtain(&self, folder: &Path) -> Result<PathBuf> {
        if let Some(release) = &self.release {
            return self.github.download(release, folder);
        }
        let status = Command::new(&self.cargo)
            .args(["install", "--git", &self.repository])
            .args(["--branch", "main", "--locked", "--force", "--root"])
            .arg(folder)
            .arg("rtq")
            // Not the caller's folder, which may choose another toolchain.
            .current_dir(folder)
            .status()
            .context("cannot run cargo, which builds the new version")?;
        if !status.success() {
            bail!("the build failed ({status}), so nothing was changed");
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

/// A step of an update, in the order they are taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Finding out what the newest version is. The caller asks GitHub for the
    /// release before `run`, so it is the one that names this step.
    LookUp,
    /// Downloading or building the new program.
    Get,
    /// Checking that the new program can read the queue.
    Check,
    /// Waiting for the running task and stopping rtq.
    Stop,
    /// Starting the new program on a copy of the queue.
    Try,
    /// Putting the new program in place and starting it.
    Install,
}

impl Step {
    pub const COUNT: usize = Step::Install as usize + 1;

    /// Which step this is, counted from 1.
    pub fn number(self) -> usize {
        self as usize + 1
    }
}

/// What an update tells whoever watches it.
#[derive(Debug, Clone, Copy)]
pub enum Progress<'a> {
    /// A step is about to start, so that a long one is not silent.
    Began(Step),
    /// These tasks are waited for before rtq stops.
    Waiting(&'a [u64]),
}

/// Updates the program at `installed`, which says it is `version`, and leaves
/// rtq running.
pub fn run(
    system: &dyn System,
    store: &Store,
    installed: &Path,
    version: &str,
    progress: &mut dyn FnMut(Progress),
) -> Result<Updated> {
    let started = Instant::now();
    let done = steps(system, store, installed, version, progress);
    let took = started.elapsed().as_secs();
    match &done {
        Ok(Updated::AlreadyNewest) => note(
            store,
            Level::Info,
            &format!("not needed, rtq {version} is built from that commit already"),
        ),
        Ok(Updated::Installed(new)) => note(
            store,
            Level::Info,
            &format!("succeeded in {took} s, from rtq {version} to {new}"),
        ),
        Err(e) => note_failure(store, version, e),
    }
    done
}

fn steps(
    system: &dyn System,
    store: &Store,
    installed: &Path,
    version: &str,
    progress: &mut dyn FnMut(Progress),
) -> Result<Updated> {
    let info = |message: &str| note(store, Level::Info, message);
    let lock = File::create(store.home.join("upgrade.lock"))?;
    if lock.try_lock().is_err() {
        bail!("another `rtq update` is going on");
    }
    let head = system.head();
    let (getting, got) = match system.downloads() {
        true => ("downloading", "downloaded"),
        false => ("building", "built"),
    };
    match &head {
        Some(head) => info(&format!("the commit to install is {head}")),
        None => info(&format!(
            "cannot tell the commit to install, so it is {got} to find out"
        )),
    }
    if head.is_some_and(|head| built_from(version, &head)) {
        // Also ends an update by hand that this one was meant to finish.
        if update::recorded(store) {
            client::end_update(store)?;
        }
        system.start(store, installed)?;
        return Ok(Updated::AlreadyNewest);
    }

    let folder = store.home.join("upgrade");
    std::fs::create_dir_all(&folder)?;
    match system.downloads() {
        true => info(&format!("{getting} the new version")),
        false => info(&format!(
            "{getting} the new version; what the build says is not kept here"
        )),
    }
    progress(Progress::Began(Step::Get));
    let began = Instant::now();
    let new_program = system.obtain(&folder)?;
    let new_version = system.version(&new_program)?;
    let took = began.elapsed().as_secs();
    info(&format!("{got} rtq {new_version} in {took} s"));
    // Beside the installed one, so that putting it in place is only a rename,
    // and so that a folder that cannot be written is found out now.
    let staged = beside(installed, "new");
    std::fs::copy(&new_program, &staged)
        .with_context(|| format!("cannot write {}", staged.display()))?;

    let new = New {
        system,
        store,
        installed,
        staged: &staged,
        version: &new_version,
    };
    // While rtq still runs, so that a program that cannot take over the queue
    // does not stop it.
    progress(Progress::Began(Step::Check));
    if let Err(e) = new.try_on_copy(&folder, false) {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    info("the new rtq can read what this one can of the queue");

    let was_running = system.running(store);
    let was_recorded = update::recorded(store);
    client::begin_update(store)?;
    info(match was_running {
        true => "asking rtq to stop",
        false => "rtq is not running",
    });
    progress(Progress::Began(Step::Stop));
    if let Err(e) = new.swap(&folder, progress) {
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
                info(&format!("started the old rtq {version} again"));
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

/// A new program, on its way into place.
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
    fn swap(&self, folder: &Path, progress: &mut dyn FnMut(Progress)) -> Result<()> {
        let info = |message: &str| note(self.store, Level::Info, message);
        let mut waiting = |ids: &[u64]| {
            let listed: Vec<String> = ids.iter().map(u64::to_string).collect();
            info(&format!("waiting for task {} to end", listed.join(", ")));
            progress(Progress::Waiting(ids));
        };
        match self.system.stop(self.store, &mut waiting)? {
            Stopped::TakenBack => bail!("the stop was taken back, so the update is given up"),
            Stopped::Stopped => info("rtq stopped"),
            Stopped::NotRunning => {}
        }
        // Those that wait for tasks end, so that none sees rtq come and go. One
        // that stays does not keep the program from being renamed.
        client::wait_for_others(self.store)?;
        // Again, as the task that was waited for has written since.
        progress(Progress::Began(Step::Try));
        self.try_on_copy(folder, true)?;
        info("the new program started on a copy of the queue");
        progress(Progress::Began(Step::Install));
        let aside = replace(self.installed, self.staged)?;
        info(&format!(
            "the new program is at {}, and the old one at {}",
            self.installed.display(),
            aside.display()
        ));
        if let Err(e) = self.first_start(self.store, self.installed, true) {
            note(self.store, Level::Warning, &format!("{e:#}"));
            put_back(self.installed, &aside, self.staged)?;
            info("the old program is back in its place");
            return Err(e);
        }
        info("the new program started on the queue");
        Ok(())
    }

    /// Checks the new program against a copy of the queue, and with `start`
    /// also starts it there.
    fn try_on_copy(&self, folder: &Path, start: bool) -> Result<()> {
        let trial = self.store.copy_for_trial(&folder.join("trial"))?;
        let tried = self.reads_all(&trial).and_then(|()| match start {
            true => {
                client::begin_update(&trial)?;
                self.first_start(&trial, self.staged, false)
            }
            false => Ok(()),
        });
        // It holds what the tasks hold, secrets too.
        let _ = std::fs::remove_dir_all(&trial.home);
        tried
    }

    /// Refuses a new program that cannot read what this one can.
    fn reads_all(&self, trial: &Store) -> Result<()> {
        let new = self.system.check(self.staged, &trial.home)?;
        if new.is_empty() {
            return Ok(());
        }
        let old = check::check(trial).problems;
        refuse(&old, &new)
    }

    fn first_start(&self, store: &Store, program: &Path, keep: bool) -> Result<()> {
        self.system
            .first_start(store, program, self.version, keep)
            .map_err(|e| FailedStart(format!("{e:#}")).into())
    }
}

/// How many of the things that stop an update are named.
const NAMED: usize = 10;

/// Why the new program, which cannot read `new`, must not replace this one,
/// which cannot read `old`. What is damaged already does not stop an update,
/// except the settings, as no rtq starts without them.
fn refuse(old: &[Problem], new: &[Problem]) -> Result<()> {
    let stops: Vec<&Problem> = new
        .iter()
        .filter(|p| p.is_settings() || !old.iter().any(|o| o.same_thing(p)))
        .collect();
    if stops.is_empty() {
        return Ok(());
    }
    let mut named: Vec<String> = stops.iter().take(NAMED).map(|p| p.to_string()).collect();
    if stops.len() > NAMED {
        named.push(format!("and {} more", stops.len() - NAMED));
    }
    bail!(
        "the new rtq cannot read all that it has to of the queue, so it is not installed: {}",
        named.join("; ")
    )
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
    use crate::release::scripted::{at, checksum, release};
    use crate::testing::{Answer, Folder, serve_paths, time_limit};

    const OLD: &str = "0.1.0 (aaaaaaa)";
    const NEW: &str = "0.1.0 (bbbbbbb)";

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(super) enum Fails {
        #[default]
        Nothing,
        Build,
        NewProgram,
        Copy,
        /// The new program cannot read the queue.
        Check,
        /// It can until rtq has stopped.
        CheckStopped,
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
        /// Whether the new program is a released one.
        pub releases: bool,
        pub running: Cell<bool>,
        pub built: Cell<bool>,
        /// The program that each first start was asked for, and whether it
        /// was to stay.
        pub tried: RefCell<Vec<(String, bool)>>,
        /// The program that each start was asked for, as it was then.
        pub started: RefCell<Vec<String>>,
        /// What the new program cannot read, where `fails` says that it fails.
        pub unread: Vec<Problem>,
        pub checks: Cell<usize>,
    }

    impl System for Fake {
        fn head(&self) -> Option<String> {
            self.head.clone()
        }

        fn downloads(&self) -> bool {
            self.releases
        }

        fn obtain(&self, folder: &Path) -> Result<PathBuf> {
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

        fn check(&self, program: &Path, home: &Path) -> Result<Vec<Problem>> {
            assert_eq!(std::fs::read_to_string(program)?, "new");
            assert!(home.ends_with("upgrade/trial"));
            self.checks.set(self.checks.get() + 1);
            let found = match self.fails {
                Fails::Check => true,
                Fails::CheckStopped => self.checks.get() == 2,
                _ => false,
            };
            let made_up = Problem {
                file: "history.jsonl".into(),
                line: Some(1),
                why: "made up".into(),
            };
            Ok(match (found, self.unread.is_empty()) {
                (false, _) => Vec::new(),
                (true, true) => vec![made_up],
                (true, false) => self.unread.clone(),
            })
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

    /// The lines that the update has put in rtq's own log, without their times.
    pub(super) fn logged(store: &Store) -> Vec<String> {
        let journal = crate::journal::Journal::new(store.log_dir());
        let text = journal.read(None, 1 << 20).unwrap().text;
        text.lines()
            .filter_map(|line| {
                // After the date and the time.
                let (level, message) = line.get(20..)?.split_once(' ')?;
                Some(format!("{level} {}", message.strip_prefix(LOGGED)?))
            })
            .collect()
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
    fn the_steps_of_an_update_are_numbered_in_the_order_they_are_named() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        // The caller names the first one itself.
        let mut numbers = vec![Step::LookUp.number()];
        run(&Fake::default(), &store, &program, OLD, &mut |progress| {
            if let Progress::Began(step) = progress {
                numbers.push(step.number());
            }
        })
        .unwrap();
        assert_eq!(numbers, [1, 2, 3, 4, 5, 6]);
        assert_eq!(Step::COUNT, 6);
    }

    #[test]
    fn each_step_of_an_update_is_in_the_log() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        let system = Fake {
            head: Some("bbbbbbb0123".into()),
            ..Fake::default()
        };
        system.running.set(true);
        updated(&system, &store, &program).unwrap();
        let lines = logged(&store);
        let wanted = [
            "info the commit to install is bbbbbbb0123",
            "info building the new version",
            "info built rtq 0.1.0 (bbbbbbb) in ",
            "info the new rtq can read what this one can of the queue",
            "info asking rtq to stop",
            "info rtq stopped",
            "info the new program started on a copy of the queue",
            "info the new program is at ",
            "info the new program started on the queue",
            "info succeeded in ",
        ];
        assert_eq!(lines.len(), wanted.len(), "{lines:#?}");
        for (line, wanted) in lines.iter().zip(wanted) {
            assert!(line.starts_with(wanted), "{line} is not {wanted}");
        }
        assert!(
            lines[9].ends_with(&format!("from rtq {OLD} to {NEW}")),
            "{lines:#?}"
        );
    }

    #[test]
    fn the_log_says_whether_the_new_program_was_downloaded_or_built() {
        let _limit = time_limit();
        for (releases, wanted) in [
            (
                true,
                [
                    "info cannot tell the commit to install, so it is downloaded to find out",
                    "info downloading the new version",
                    "info downloaded rtq ",
                ],
            ),
            (
                false,
                [
                    "info cannot tell the commit to install, so it is built to find out",
                    "info building the new version; what the build says is not kept here",
                    "info built rtq ",
                ],
            ),
        ] {
            let (_folder, store, program) = installed();
            let system = Fake {
                releases,
                ..Fake::default()
            };
            updated(&system, &store, &program).unwrap();
            let lines = logged(&store);
            for (line, wanted) in lines.iter().zip(wanted) {
                assert!(line.starts_with(wanted), "{line} is not {wanted}");
            }
        }
    }

    #[test]
    fn why_an_update_failed_and_what_was_done_about_it_is_in_the_log() {
        let _limit = time_limit();
        let (_folder, store, program) = installed();
        let system = Fake {
            fails: Fails::Start,
            ..Fake::default()
        };
        system.running.set(true);
        updated(&system, &store, &program).unwrap_err();
        let lines = logged(&store);
        let end = [
            "warning the new rtq failed to start: does not start".to_string(),
            "info the old program is back in its place".to_string(),
            format!("info started the old rtq {OLD} again"),
            format!(
                "error failed, from rtq {OLD}: the update failed, and rtq {OLD} is back: the new \
                 rtq failed to start: does not start"
            ),
        ];
        assert!(lines.ends_with(&end), "{lines:#?}");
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

    /// Where each file that is damaged here leaves an update: `new` is what
    /// the new program cannot read, `old` what was damaged before.
    #[test]
    fn a_program_that_cannot_read_the_queue_is_not_installed() {
        let _limit = time_limit();
        for file in [
            "config.toml",
            "tasks/1/task.json",
            "tasks/2/task.json",
            "history.jsonl",
        ] {
            for fails in [Fails::Check, Fails::CheckStopped] {
                let (_folder, store, program) = installed();
                let system = Fake {
                    fails,
                    unread: vec![Problem {
                        file: file.into(),
                        line: None,
                        why: "it is new".into(),
                    }],
                    ..Fake::default()
                };
                system.running.set(true);
                let e = updated(&system, &store, &program).unwrap_err();
                let said = format!("{e:#}");
                assert!(said.ends_with(&format!(": {file}: it is new")), "{said}");
                assert_eq!(read(&program), "old");
                assert!(!program.with_file_name("rtq.new.exe").exists());
                assert!(!store.home.join("upgrade/trial").exists());
                assert!(!update::recorded(&store));
                assert!(system.running.get() && system.tried.borrow().is_empty());
                // Found before the stop, rtq is never stopped.
                let started: &[&str] = match fails {
                    Fails::Check => &[],
                    _ => &["old"],
                };
                assert_eq!(*system.started.borrow(), started);
            }
        }
    }

    #[test]
    fn what_was_damaged_before_does_not_stop_an_update() {
        let _limit = time_limit();
        let (folder, store, program) = installed();
        folder.write("tasks/1/task.json", "half");
        folder.write("tasks/1/usage.json/a folder", "");
        folder.write("history.jsonl", "half\n");
        let unread = check::check(&store).problems;
        assert_eq!(unread.len(), 3, "{unread:?}");
        let system = Fake {
            fails: Fails::Check,
            // The folder is not copied, so the new program does not see it.
            unread: unread
                .into_iter()
                .filter(|p| p.file != "tasks/1/usage.json")
                .collect(),
            ..Fake::default()
        };
        let done = updated(&system, &store, &program).unwrap();
        assert_eq!(done, Updated::Installed(NEW.to_string()));
    }

    #[test]
    fn only_the_same_thing_damaged_before_lets_an_update_on() {
        let at = |file: &str, line, why: &str| Problem {
            file: file.into(),
            line,
            why: why.into(),
        };
        let old = [at("history.jsonl", Some(1), "old words")];
        assert!(refuse(&old, &[at("history.jsonl", Some(1), "new words")]).is_ok());
        for new in [
            at("history.jsonl", Some(2), "old words"),
            at("parts.jsonl", Some(1), "old words"),
        ] {
            assert!(refuse(&old, std::slice::from_ref(&new)).is_err(), "{new:?}");
        }
        // No rtq starts without its settings, so those stop it all the same.
        let settings = [at("config.toml", None, "bad")];
        assert!(refuse(&settings, &settings).is_err());
    }

    #[test]
    fn only_so_many_of_what_stops_an_update_are_named() {
        let new: Vec<Problem> = (1..=12)
            .map(|line| Problem {
                file: "parts.jsonl".into(),
                line: Some(line),
                why: "bad".into(),
            })
            .collect();
        let said = refuse(&[], &new).unwrap_err().to_string();
        assert!(said.contains("line 10: bad; and 2 more"), "{said}");
        assert!(!said.contains("line 11"), "{said}");
        let said = refuse(&[], &new[..10]).unwrap_err().to_string();
        assert!(said.ends_with("line 10: bad"), "{said}");
        assert!(refuse(&new, &new).is_ok());
    }

    #[test]
    fn the_new_program_says_what_it_cannot_read() {
        let folder = Folder::new();
        let asked = |name, windows: &str, unix: &str| {
            let program = scripted::program(&folder, name, windows, unix);
            struct Real;
            impl System for Real {
                fn head(&self) -> Option<String> {
                    None
                }
                fn downloads(&self) -> bool {
                    false
                }

                fn obtain(&self, _: &Path) -> Result<PathBuf> {
                    bail!("not built")
                }
            }
            Real.check(&program, folder.path())
        };
        let none = r#"{"problems":[]}"#;
        let one = r#"{"problems":[{"file":"a","why":"b"}]}"#;
        let found = asked("none", &format!("echo {none}"), &format!("echo '{none}'"));
        assert_eq!(found.unwrap(), []);
        let found = asked(
            "one",
            &format!("echo {one}\r\nexit /b 125"),
            &format!("echo '{one}'\nexit 125"),
        );
        assert_eq!(found.unwrap().len(), 1);
        let failed = asked(
            "failed",
            &format!("echo {none}\r\nexit /b 1"),
            &format!("echo '{none}'\nexit 1"),
        );
        assert!(failed.is_err());
        assert!(asked("mute", "exit /b 0", "exit 0").is_err());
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

        fn downloads(&self) -> bool {
            false
        }

        fn obtain(&self, _: &Path) -> Result<PathBuf> {
            let version = format!("echo rtq {NEW}");
            Ok(scripted::program(
                &self.0,
                "built",
                &format!("if \"%1\"==\"--version\" ({version}& exit /b 0)\r\nexit /b 9"),
                &format!("[ \"$1\" = --version ] && {{ echo 'rtq {NEW}'; exit 0; }}\nexit 9"),
            ))
        }

        fn check(&self, _: &Path, _: &Path) -> Result<Vec<Problem>> {
            Ok(Vec::new())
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
                fn downloads(&self) -> bool {
                    false
                }

                fn obtain(&self, _: &Path) -> Result<PathBuf> {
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
            github: GitHub::new(),
        };
        let good = cargo("good", ">asked echo %*", "echo \"$@\" > asked");
        let built = good.obtain(&into).unwrap();
        let name = format!("rtq{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(built, into.join("bin").join(name));
        // Run from the folder itself, with a root of its own.
        let asked = std::fs::read_to_string(into.join("asked")).unwrap();
        let wanted = "install --git https://example.invalid/rtq --branch main --locked --force \
                      --root ";
        assert!(asked.replace('"', "").starts_with(wanted), "{asked}");
        assert!(asked.trim().replace('"', "").ends_with(" rtq"), "{asked}");
        assert!(cargo("bad", "exit /b 1", "exit 1").obtain(&into).is_err());
        let none = Source {
            cargo: folder.path().join("none").into(),
            ..Source::main()
        };
        assert!(none.obtain(&into).is_err());
    }

    #[test]
    fn the_commit_is_the_one_of_the_release_or_the_head_of_main() {
        let _limit = time_limit();
        let server = serve_paths(vec![
            ("/commits/main".to_string(), Answer::ok(b"aaaaaaaaaa")),
            ("/commits/v1.2.3".to_string(), Answer::ok(b"bbbbbbbbbb")),
        ]);
        let source = |release| Source {
            release,
            github: at(server.clone()),
            ..Source::main()
        };
        let released = |tag: &str| {
            source(Some(Release {
                tag: tag.into(),
                files: Vec::new(),
            }))
        };
        assert_eq!(source(None).head().as_deref(), Some("aaaaaaaaaa"));
        assert_eq!(released("v1.2.3").head().as_deref(), Some("bbbbbbbbbb"));
        assert_eq!(released("none").head(), None);
        assert!(released("v1.2.3").downloads() && !source(None).downloads());
    }

    #[test]
    fn a_release_is_downloaded_and_not_built() {
        let _limit = time_limit();
        let folder = Folder::new();
        let (github, release) = release(Answer::ok(b"new"), &checksum(b"new"));
        let source = Source {
            cargo: folder.path().join("none").into(),
            github,
            ..Source::release(release)
        };
        let new = source.obtain(folder.path()).unwrap();
        assert_eq!(read(&new), "new");
    }

    #[test]
    fn the_code_comes_from_the_repository_of_this_program() {
        let source = Source::main();
        assert_eq!(source.repository, env!("CARGO_PKG_REPOSITORY"));
        assert_eq!(source.release, None);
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

    use super::tests::{Fails, Fake, installed, logged, read};
    use super::*;

    fn problems() -> impl Strategy<Value = Vec<Problem>> {
        let file = select(&["config.toml", "tasks/1/task.json", "history.jsonl"][..]);
        let line = proptest::option::of(1..4u64);
        let one = (file, line, "[ab]").prop_map(|(file, line, why)| Problem {
            file: file.into(),
            line,
            why,
        });
        proptest::collection::vec(one, 0..6)
    }

    proptest! {
        /// An update is refused for exactly what is newly unreadable, and for
        /// settings that cannot be read.
        #[test]
        fn only_what_is_newly_unreadable_stops_an_update(old in problems(), new in problems()) {
            let stops = new.iter().any(|n| {
                n.file == "config.toml"
                    || !old.iter().any(|o| o.file == n.file && o.line == n.line)
            });
            prop_assert_eq!(refuse(&old, &new).is_err(), stops);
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
                Fails::Check,
                Fails::CheckStopped,
                Fails::Stop,
                Fails::TakenBack,
                Fails::Trial,
                Fails::Start,
            ][..]),
            newest: bool,
            releases: bool,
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
                releases,
                ..Fake::default()
            };
            system.running.set(running);
            let mut named = Vec::new();
            let done = run(&system, &store, &program, "0.1.0 (aaaaaaa)", &mut |progress| {
                if let Progress::Began(step) = progress {
                    named.push(step);
                }
            });

            // Each step is named before its work, so the last one named is the
            // one that failed.
            let steps = [Step::Get, Step::Check, Step::Stop, Step::Try, Step::Install];
            let reached = match fails {
                _ if newest => 0,
                Fails::Build | Fails::NewProgram => 1,
                Fails::Check => 2,
                Fails::Stop | Fails::TakenBack => 3,
                Fails::CheckStopped | Fails::Trial => 4,
                _ => 5,
            };
            prop_assert_eq!(&named, &steps[..reached]);

            let replaced = !newest && fails == Fails::Nothing;
            let failed_start = !newest && matches!(fails, Fails::Trial | Fails::Start);
            prop_assert_eq!(read(&program), if replaced { "new" } else { "old" });
            prop_assert!(!program.with_file_name("rtq.new.exe").exists());
            prop_assert_eq!(done.is_ok(), newest || fails == Fails::Nothing);
            // Only an update by hand that this one could not finish stands,
            // unless the new program failed to start.
            let stands = by_hand && done.is_err() && !failed_start;
            prop_assert_eq!(update::recorded(&store), stands);
            // One stopped for an update by hand stays stopped when this one
            // fails after the stop.
            let left_stopped = by_hand && !newest && fails == Fails::CheckStopped;
            if done.is_ok() || failed_start || (running && !left_stopped) {
                prop_assert!(system.running.get());
            }
            // The log says once how it ended, and last of all.
            let lines = logged(&store);
            let outcomes = ["info succeeded", "info not needed", "error failed"];
            let said: Vec<usize> = (0..lines.len())
                .filter(|&i| outcomes.iter().any(|o| lines[i].starts_with(o)))
                .collect();
            prop_assert_eq!(&said, &[lines.len() - 1], "{:?}", lines);
            let outcome = match (newest, replaced) {
                (true, _) => outcomes[1],
                (false, true) => outcomes[0],
                (false, false) => outcomes[2],
            };
            prop_assert!(lines[said[0]].starts_with(outcome), "{:?}", lines);
        }
    }
}
