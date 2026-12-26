//! The system calls rtq needs, behind a safe interface: process trees, starting
//! the background process, the named mutex and the Windows message loop.
//!
//! All unsafe code of the project is in this crate. Nothing it offers is unsafe
//! to call.

#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows {
    use std::io;
    use std::marker::PhantomData;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    use windows_sys::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation, WAIT_ABANDONED,
        WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        CreateMutexW, OpenThread, ReleaseMutex, ResumeThread, THREAD_SUSPEND_RESUME,
        WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, IDYES, KillTimer, MB_DEFBUTTON2, MB_ICONWARNING,
        MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MSG, MessageBoxW, SetTimer, TranslateMessage,
    };

    fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is valid and nothing else owns it.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }

    /// A process and everything it starts, held in a job object. If rtq dies,
    /// Windows closes the job and ends the whole tree.
    pub struct ProcessTree {
        job: OwnedHandle,
    }

    impl ProcessTree {
        pub fn spawn(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
            // SAFETY: no security attributes and no name.
            let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
            let tree = ProcessTree { job };
            tree.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
            // Suspended, so it cannot start children before it is in the job.
            command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
            let mut child = command.spawn()?;
            // SAFETY: both handles are open.
            let assigned = unsafe {
                AssignProcessToJobObject(tree.job.as_raw_handle(), child.as_raw_handle())
            };
            let started = if assigned == 0 {
                Err(io::Error::last_os_error())
            } else {
                resume(child.id())
            };
            if let Err(e) = started {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
            Ok((child, tree))
        }

        fn set_limits(&self, flags: u32) -> io::Result<()> {
            // SAFETY: the struct is plain data, and zero is a valid value.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = flags;
            // SAFETY: the pointer and size describe `info`.
            let ok = unsafe {
                SetInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of_val(&info) as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn kill(&self) {
            // SAFETY: the job handle is open.
            unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
        }

        /// Lets go of a task that ended by itself. Helpers it left behind, such
        /// as compiler servers, keep running.
        pub fn release(self) {
            let _ = self.set_limits(0);
        }
    }

    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: plain snapshot call.
        let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
        // SAFETY: plain data.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: the snapshot is open and `dwSize` is set.
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: opening a thread by id.
                let thread =
                    owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) })?;
                // SAFETY: the thread handle is open.
                if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        Err(io::Error::other("the new process has no thread to resume"))
    }

    /// Starts a process that outlives the one that starts it.
    pub fn spawn_detached(mut command: Command) -> io::Result<()> {
        // Otherwise the new process inherits the caller's output pipes, and a
        // caller that reads them to the end waits for as long as it lives.
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: changing a flag on our own handles; failure is harmless.
            let handle = unsafe { GetStdHandle(id) };
            // SAFETY: as above.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Breaking away keeps it alive when the caller's job object is closed.
        // Some jobs forbid that, and then it starts inside the job.
        let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        command.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB);
        if command.spawn().is_err() {
            command.creation_flags(flags);
            command.spawn()?;
        }
        Ok(())
    }

    /// A named Windows mutex that is not held.
    pub struct ExternalLock {
        mutex: OwnedHandle,
    }

    /// The mutex, held until this is dropped. It cannot move to another thread,
    /// because Windows lets only the thread that took a mutex release it.
    pub struct ExternalGuard {
        mutex: OwnedHandle,
        _same_thread: PhantomData<*const ()>,
    }

    impl ExternalLock {
        pub fn open(name: &str) -> io::Result<ExternalLock> {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: `wide` ends with a zero and outlives the call.
            let mutex = owned(unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) })?;
            Ok(ExternalLock { mutex })
        }

        /// Waits up to `millis` for the mutex. Gives the lock back when another
        /// still holds it.
        pub fn acquire(self, millis: u32) -> Result<ExternalGuard, ExternalLock> {
            // SAFETY: the handle is open.
            let result = unsafe { WaitForSingleObject(self.mutex.as_raw_handle(), millis) };
            // Abandoned means the last owner died; the mutex is ours.
            if result == WAIT_OBJECT_0 || result == WAIT_ABANDONED {
                Ok(ExternalGuard {
                    mutex: self.mutex,
                    _same_thread: PhantomData,
                })
            } else {
                Err(self)
            }
        }
    }

    impl Drop for ExternalGuard {
        fn drop(&mut self) {
            // SAFETY: the handle is open, and this thread holds the mutex.
            unsafe { ReleaseMutex(self.mutex.as_raw_handle()) };
        }
    }

    /// Shows a yes or no question in a window of its own, with "No" selected,
    /// and waits for the answer. Returns whether it was "Yes".
    pub fn confirm(title: &str, text: &str) -> bool {
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
        let (title, text) = (wide(title), wide(text));
        let style = MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND | MB_TOPMOST;
        // SAFETY: no owner window, and both strings end with a zero and outlive
        // the call.
        let answer =
            unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) };
        answer == IDYES
    }

    /// Handles the window messages of this thread, which a tray icon needs, and
    /// calls `after` after each one and at least every `every_millis`. Returns
    /// when the thread is told to quit.
    pub fn run_message_loop(every_millis: u32, mut after: impl FnMut()) {
        // SAFETY: a thread timer without a window or callback.
        let timer = unsafe { SetTimer(std::ptr::null_mut(), 0, every_millis, None) };
        // SAFETY: the struct is plain data, and zero is a valid value.
        let mut message: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: `message` is valid for writes.
        while unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } > 0 {
            // SAFETY: the message was filled in by GetMessageW.
            unsafe { TranslateMessage(&message) };
            // SAFETY: the same message.
            unsafe { DispatchMessageW(&message) };
            after();
        }
        // SAFETY: stops the timer started above.
        unsafe { KillTimer(std::ptr::null_mut(), timer) };
    }
}
#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};

    /// A process group. Unlike a Windows job, it survives if rtq dies.
    pub struct ProcessTree {
        group: i32,
    }

    impl ProcessTree {
        pub fn spawn(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
            let child = command.process_group(0).spawn()?;
            let group = child.id() as i32;
            Ok((child, ProcessTree { group }))
        }

        pub fn kill(&self) {
            // SAFETY: signalling a process group.
            unsafe { libc::killpg(self.group, libc::SIGKILL) };
        }

        pub fn release(self) {}
    }

    pub fn spawn_detached(mut command: Command) -> io::Result<()> {
        command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }

    pub struct ExternalLock;

    pub struct ExternalGuard;

    // There is nothing to release, but callers drop it as they do on Windows.
    impl Drop for ExternalGuard {
        fn drop(&mut self) {}
    }

    impl ExternalLock {
        pub fn open(_name: &str) -> io::Result<ExternalLock> {
            Err(io::Error::other("external_lock only works on Windows"))
        }

        pub fn acquire(self, _millis: u32) -> Result<ExternalGuard, ExternalLock> {
            Ok(ExternalGuard)
        }
    }
}
