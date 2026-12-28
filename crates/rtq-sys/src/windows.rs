use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::{Change, Process};

use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    FILETIME, HANDLE, INVALID_HANDLE_VALUE, UNICODE_STRING, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{
    STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::IO::{
    CreateIoCompletionPort, GetQueuedCompletionStatus, PostQueuedCompletionStatus,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectAssociateCompletionPortInformation, JobObjectBasicAccountingInformation,
    JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS, JOB_OBJECT_MSG_EXIT_PROCESS, JOB_OBJECT_MSG_NEW_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    GetProcessTimes, OpenProcess, OpenThread, PROCESS_BASIC_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    ResumeThread, THREAD_SUSPEND_RESUME, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, IDYES, KillTimer, MB_DEFBUTTON2, MB_ICONWARNING,
    MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MSG, MessageBoxW, SetTimer, TranslateMessage,
};

/// A message of our own, unlike any that a job sends.
const WAKE: u32 = u32::MAX;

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
    /// Where the job reports the processes that start and end in it.
    port: OwnedHandle,
}

impl ProcessTree {
    pub fn spawn(command: &mut Command) -> io::Result<(Child, ProcessTree)> {
        // SAFETY: no security attributes and no name.
        let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
        // SAFETY: a new port that is tied to no file.
        let port = owned(unsafe {
            CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1)
        })?;
        let tree = ProcessTree { job, port };
        // Before the first process, so that none is left unreported.
        tree.report_to_port()?;
        tree.set_limits(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        // Suspended, so it cannot start children before it is in the job.
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        // SAFETY: both handles are open.
        let assigned =
            unsafe { AssignProcessToJobObject(tree.job.as_raw_handle(), child.as_raw_handle()) };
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

    fn report_to_port(&self) -> io::Result<()> {
        let info = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
            CompletionKey: std::ptr::null_mut(),
            CompletionPort: self.port.as_raw_handle(),
        };
        // SAFETY: the pointer and size describe `info`.
        let ok = unsafe {
            SetInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectAssociateCompletionPortInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Waits for a process of the tree to start or end. `None` when nothing
    /// happened in that time. Windows does not promise to report every one.
    pub fn next_change(&self, wait: Duration) -> Option<Change> {
        let millis = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
        let (mut message, mut key, mut value) = (0, 0, std::ptr::null_mut());
        // SAFETY: the port is open, and all three are valid for writes.
        let ok = unsafe {
            GetQueuedCompletionStatus(
                self.port.as_raw_handle(),
                &mut message,
                &mut key,
                &mut value,
                millis,
            )
        };
        if ok == 0 {
            return None;
        }
        // For a job, the pointer holds a process id and points at nothing.
        let pid = value as usize as u32;
        match message {
            WAKE => Some(Change::Woken),
            JOB_OBJECT_MSG_NEW_PROCESS => Some(Change::Started(pid)),
            JOB_OBJECT_MSG_EXIT_PROCESS | JOB_OBJECT_MSG_ABNORMAL_EXIT_PROCESS => {
                Some(Change::Ended(pid))
            }
            // Other news about the job, which is not asked for.
            _ => None,
        }
    }

    /// Makes `next_change` return `Woken`, after what was reported before.
    pub fn wake(&self) {
        // SAFETY: the port is open, and no structure is passed along.
        unsafe { PostQueuedCompletionStatus(self.port.as_raw_handle(), WAKE, 0, std::ptr::null()) };
    }

    pub fn kill(&self) {
        // SAFETY: the job handle is open.
        unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) };
    }

    /// The processes in the job that have not ended. `_known` is for
    /// systems that cannot say which processes belong to a task.
    pub fn processes(&self, _known: &[(u32, u64)]) -> Vec<Process> {
        self.ids()
            .into_iter()
            .filter_map(|pid| self.process(pid))
            .filter(|p| p.ended_ms.is_none())
            .collect()
    }

    /// The CPU time that the processes of the tree have had, also those
    /// that have ended. `_known` is for other systems.
    pub fn cpu_time(&self, _known: &[(u32, u64)]) -> Option<Duration> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the job is open, and the pointer and size describe `info`.
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        // Counted in steps of 100 ns.
        let steps = u64::try_from(info.TotalUserTime + info.TotalKernelTime).ok()?;
        (ok != 0).then(|| Duration::from_nanos(steps.saturating_mul(100)))
    }

    /// The id and stamp of each process that has not ended. No stamp is
    /// needed here.
    pub fn members_now(&self, _known: &[(u32, u64)]) -> Vec<(u32, u64)> {
        self.ids().into_iter().map(|pid| (pid, 0)).collect()
    }

    /// One process of the tree, which may have just ended. `None` if it can
    /// no longer be opened.
    pub fn process(&self, pid: u32) -> Option<Process> {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let process = open(pid, access).ok()?;
        let mut inside = 0;
        // SAFETY: both handles are open, and `inside` is valid for writes.
        let ok = unsafe {
            IsProcessInJob(
                process.as_raw_handle(),
                self.job.as_raw_handle(),
                &mut inside,
            )
        };
        // Its id may by now be that of another process.
        if ok == 0 || inside == 0 {
            return None;
        }
        // SAFETY: the handle is open. A wait of no time only asks.
        let running = unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_TIMEOUT;
        let (stamp, exited) = times(&process)?;
        Some(Process {
            pid,
            parent: parent(&process)?,
            stamp,
            started_ms: unix_ms(stamp),
            ended_ms: (!running).then(|| unix_ms(exited)),
            name: name(&process).unwrap_or_default(),
        })
    }

    /// The ids of the processes in the job.
    fn ids(&self) -> Vec<u32> {
        let mut room = 256;
        loop {
            // One id is part of the struct. `usize` keeps it aligned.
            let header = size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() / size_of::<usize>();
            let mut buffer = vec![0usize; header + room];
            let bytes = size_of_val(buffer.as_slice()) as u32;
            // SAFETY: the pointer and size describe `buffer`.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    buffer.as_mut_ptr().cast(),
                    bytes,
                    std::ptr::null_mut(),
                )
            };
            let list = buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            // SAFETY: the buffer is aligned, and large enough for the struct.
            let list_header = unsafe { list.read() };
            let assigned = list_header.NumberOfAssignedProcesses as usize;
            // It fails when not all of them fit.
            if assigned > room {
                room = assigned * 2;
                continue;
            }
            if ok == 0 {
                return Vec::new();
            }
            let first = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList)
                / size_of::<usize>();
            return buffer[first..]
                .iter()
                .take(list_header.NumberOfProcessIdsInList as usize)
                .map(|&id| id as u32)
                .collect();
        }
    }

    /// Lets go of a task that ended by itself. Helpers it left behind, such
    /// as compiler servers, keep running.
    pub fn release(self) {
        let _ = self.set_limits(0);
    }
}

fn open(pid: u32, access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: opening a process by id.
    owned(unsafe { OpenProcess(access, 0, pid) })
}

/// When a process started and ended, in the units of `FILETIME`. The end
/// means nothing while it runs.
fn times(process: &OwnedHandle) -> Option<(u64, u64)> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: the handle is open and all four are valid for writes.
    let ok = unsafe { GetProcessTimes(process.as_raw_handle(), created, exited, kernel, user) };
    let whole = |t: FILETIME| u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime);
    (ok != 0).then(|| (whole(times[0]), whole(times[1])))
}

/// The id of the process that started this one.
fn parent(process: &OwnedHandle) -> Option<u32> {
    // SAFETY: plain data, and zero is a valid value.
    let mut info: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = size_of_val(&info) as u32;
    // SAFETY: the handle is open, and the pointer and size describe `info`.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessBasicInformation,
            (&raw mut info).cast(),
            size,
            std::ptr::null_mut(),
        )
    };
    (status >= 0).then_some(info.InheritedFromUniqueProcessId as u32)
}

/// The file name of the program.
fn name(process: &OwnedHandle) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    // SAFETY: the handle is open, and `length` is the size of `path`.
    let ok = unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, path.as_mut_ptr(), &mut length)
    };
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(path.get(..length as usize)?);
    path.rsplit('\\').next().map(str::to_string)
}

/// `FILETIME` counts 100 ns steps from 1601.
fn unix_ms(filetime: u64) -> u64 {
    (filetime / 10_000).saturating_sub(11_644_473_600_000)
}

/// The command line of a running process, if it can be read.
pub fn command_line(pid: u32) -> Option<String> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    // A command line has at most 32767 characters. `u64` keeps the struct
    // at the start aligned.
    let mut buffer = vec![0u64; 8200];
    let bytes = size_of_val(buffer.as_slice()) as u32;
    // SAFETY: the handle is open, and the pointer and size describe `buffer`.
    let status = unsafe {
        NtQueryInformationProcess(
            process.as_raw_handle(),
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            bytes,
            std::ptr::null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    // SAFETY: the buffer now starts with this struct, and is aligned for it.
    let text = unsafe { buffer.as_ptr().cast::<UNICODE_STRING>().read() };
    // The text is further on in the same buffer.
    let offset = (text.Buffer as usize).checked_sub(buffer.as_ptr() as usize)?;
    let bytes: Vec<u8> = buffer.iter().flat_map(|word| word.to_ne_bytes()).collect();
    let text = bytes.get(offset..offset + usize::from(text.Length))?;
    let units: Vec<u16> = text
        .as_chunks()
        .0
        .iter()
        .map(|&pair| u16::from_ne_bytes(pair))
        .collect();
    Some(String::from_utf16_lossy(&units))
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
    // The new process gets none of our handles. It would otherwise hold the
    // caller's output pipes open, so that a caller reading them to the end
    // waits for as long as it lives, and keep the web connections of the
    // process it replaces from closing.
    command
        .inherit_handles(false)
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

/// For a process started by `spawn_detached`: its standard handle values
/// stand for nothing it was given, so it lets go of them and what it prints
/// is dropped.
pub fn close_std_handles() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: only changes which handle the process uses for this; a
        // null handle means none, and nothing is closed.
        unsafe { SetStdHandle(id, std::ptr::null_mut()) };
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
    let answer = unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), style) };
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
