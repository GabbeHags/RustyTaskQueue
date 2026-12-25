//! The parts that differ between operating systems: process trees, starting the
//! background process, and the optional named mutex. The system calls are made
//! by other crates, so that this one needs no unsafe code.

#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows {
    use std::any::Any;
    use std::io;
    use std::path::Path;
    use std::process::{Command, ExitStatus};
    use std::sync::mpsc::{Receiver, Sender, channel};

    use named_lock::NamedLock;
    use process_wrap::std::{
        ChildWrapper, CommandWrap, CreationFlags, JobObject, JobObjectChild, JobObjectHandle,
        KillOnDrop,
    };
    use winsafe::co::CREATE;

    /// The process a task started with.
    pub struct Leader(Box<dyn ChildWrapper>);

    impl Leader {
        /// Waits for that process alone, not for helpers it leaves behind.
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            self.0.inner_mut().wait()
        }
    }

    /// A process and everything it starts, held in a job object. If rtq dies,
    /// Windows closes the job and ends the whole tree.
    pub struct ProcessTree {
        job: JobObjectHandle,
    }

    impl ProcessTree {
        pub fn spawn(command: Command) -> io::Result<(Leader, ProcessTree)> {
            let mut wrap = CommandWrap::from(command);
            // The job object starts the process suspended, so that it cannot
            // start children before it is in the job.
            wrap.wrap(CreationFlags(CREATE::NO_WINDOW.raw()))
                .wrap(KillOnDrop)
                .wrap(JobObject);
            let child = wrap.spawn()?;
            let job = (child.as_ref() as &dyn Any)
                .downcast_ref::<JobObjectChild>()
                .ok_or_else(|| io::Error::other("the task did not get a job object"))?
                .job_handle()
                .clone();
            Ok((Leader(child), ProcessTree { job }))
        }

        pub fn kill(&self) {
            let _ = self.job.terminate(1);
        }

        /// Lets go of a task that ended by itself. Helpers it left behind, such
        /// as compiler servers, keep running until rtq exits.
        pub fn release(self) {
            // Closing the job would end them, so its handle stays open.
            std::mem::forget(self.job);
        }
    }

    /// Starts `rtq daemon --here` in `home`, as a process that outlives this one.
    pub fn spawn_detached(program: &Path, home: &Path) -> io::Result<()> {
        let line = format!("\"{}\" daemon --here", program.display());
        let home = home.display().to_string();
        let start = |flags: CREATE| {
            // Nothing is inherited. `std::process` would pass on the caller's
            // output pipes, and a caller that reads them to the end would then
            // wait for as long as the new process lives.
            winsafe::CreateProcess(
                None,
                Some(&line),
                None,
                None,
                false,
                flags,
                &[],
                Some(&home),
                &mut winsafe::STARTUPINFO::default(),
            )
            .map(drop)
        };
        // Breaking away keeps it alive when the caller's job object is closed.
        // Some jobs forbid that, and then it starts inside the job.
        let flags = CREATE::NO_WINDOW | CREATE::NEW_PROCESS_GROUP;
        start(flags | CREATE::BREAKAWAY_FROM_JOB)
            .or_else(|_| start(flags))
            .map_err(|e| io::Error::from_raw_os_error(e.raw() as i32))
    }

    /// A named Windows mutex in the `Global\` namespace.
    pub struct ExternalLock(NamedLock);

    /// The mutex is held until this is dropped.
    pub struct ExternalGuard {
        _release: Sender<()>,
    }

    impl ExternalLock {
        pub fn open(name: &str) -> io::Result<ExternalLock> {
            let name = name.strip_prefix("Global\\").unwrap_or(name);
            NamedLock::create(name)
                .map(ExternalLock)
                .map_err(io::Error::other)
        }

        /// Asks for the mutex; the guard arrives when it is free. Dropping the
        /// receiver gives the request up.
        ///
        /// A thread of its own waits and holds it: a mutex belongs to one
        /// thread, and a blocked waiter gets its turn, where one that only
        /// looks now and then could be passed over for ever.
        pub fn request(self) -> Receiver<io::Result<ExternalGuard>> {
            let (got, wanted) = channel();
            std::thread::spawn(move || match self.0.lock() {
                Ok(guard) => {
                    let (release, released) = channel();
                    if got.send(Ok(ExternalGuard { _release: release })).is_ok() {
                        // Ends when the other side drops the guard.
                        let _ = released.recv();
                    }
                    drop(guard);
                }
                Err(e) => {
                    let _ = got.send(Err(io::Error::other(e)));
                }
            });
            wanted
        }
    }
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::mpsc::Receiver;

    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    pub struct Leader(Child);

    impl Leader {
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            self.0.wait()
        }
    }

    /// A process group. Unlike a Windows job, it survives if rtq dies.
    pub struct ProcessTree {
        group: Pid,
    }

    impl ProcessTree {
        pub fn spawn(mut command: Command) -> io::Result<(Leader, ProcessTree)> {
            let child = command.process_group(0).spawn()?;
            let group = Pid::from_raw(child.id() as i32);
            Ok((Leader(child), ProcessTree { group }))
        }

        pub fn kill(&self) {
            let _ = killpg(self.group, Signal::SIGKILL);
        }

        pub fn release(self) {}
    }

    pub fn spawn_detached(program: &Path, home: &Path) -> io::Result<()> {
        Command::new(program)
            .args(["daemon", "--here"])
            .current_dir(home)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }

    pub struct ExternalLock;

    pub struct ExternalGuard;

    impl ExternalLock {
        pub fn open(_name: &str) -> io::Result<ExternalLock> {
            Err(io::Error::other("external_lock only works on Windows"))
        }

        pub fn request(self) -> Receiver<io::Result<ExternalGuard>> {
            std::sync::mpsc::channel().1
        }
    }
}
