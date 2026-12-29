use std::fs;
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{GENERIC_ALL, HWND};
use windows_sys::Win32::System::Console::GetStdHandle;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, SetThreadDesktop,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DM_GETDEFID, FindWindowW, GWL_EXSTYLE, GetDlgItem, GetWindowLongW, IDNO, IsWindowVisible,
    PostMessageW, PostQuitMessage, SendMessageW, WM_COMMAND, WS_EX_TOPMOST,
};

use super::*;

/// No step of a test takes nearly this long unless something is broken.
const PATIENCE: Duration = Duration::from_secs(10);

/// A process that runs until its input is closed.
pub(super) fn waiting() -> Command {
    let mut command = Command::new("cmd");
    command
        .args(["/d", "/c", "set /p x="])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    command
}

fn until(mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + PATIENCE;
    while Instant::now() < end {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

/// `Child::wait` would close the input first, which ends the process by itself.
pub(super) fn exit_of(child: &mut Child) -> ExitStatus {
    let mut status = None;
    until(|| {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    status.expect("the process did not end")
}

fn end(child: &mut Child) {
    drop(child.stdin.take());
    exit_of(child);
}

fn reports(tree: &ProcessTree, wanted: impl Fn(&Change) -> bool) -> bool {
    until(|| tree.next_change(PATIENCE).is_some_and(|c| wanted(&c)))
}

fn join_job(tree: &ProcessTree, child: &Child) {
    // SAFETY: both handles are open.
    let ok = unsafe { AssignProcessToJobObject(tree.job.as_raw_handle(), child.as_raw_handle()) };
    assert_ne!(ok, 0);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn refuses_what_is_no_handle() {
    assert!(owned(std::ptr::null_mut()).is_err());
    assert!(owned(INVALID_HANDLE_VALUE).is_err());
}

#[test]
fn puts_flags_together() {
    assert_eq!(union(&[0b011, 0b110]), 0b111);
    assert_eq!(union(&[]), 0);
}

#[test]
fn never_waits_for_ever() {
    assert_eq!(millis(Duration::from_millis(5)), 5);
    assert_eq!(
        millis(Duration::from_millis(u64::from(u32::MAX))),
        u32::MAX - 1
    );
    assert_eq!(millis(Duration::MAX), u32::MAX - 1);
}

#[test]
fn counts_cpu_time_in_steps_of_100_ns() {
    assert_eq!(cpu_from_steps(2, 3), Some(Duration::from_nanos(500)));
    assert_eq!(cpu_from_steps(-1, 0), None);
}

#[test]
fn reads_a_file_time() {
    let time = FILETIME {
        dwLowDateTime: 7,
        dwHighDateTime: 2,
    };
    assert_eq!(whole(time), 2 * (1 << 32) + 7);
    // The first moment of 1970.
    assert_eq!(unix_ms(116_444_736_000_000_000), 0);
    assert_eq!(unix_ms(116_444_736_000_010_000), 1);
}

#[test]
fn reports_processes_that_start_and_end_and_can_be_woken() {
    let (mut child, tree) = ProcessTree::spawn(&mut waiting()).unwrap();
    let pid = child.id();
    assert!(reports(
        &tree,
        |c| matches!(c, Change::Started(p) if *p == pid)
    ));
    end(&mut child);
    assert!(reports(
        &tree,
        |c| matches!(c, Change::Ended(p) if *p == pid)
    ));
    tree.wake();
    assert!(reports(&tree, |c| matches!(c, Change::Woken)));
}

#[test]
fn ends_the_tree_when_dropped_or_killed_but_not_when_released() {
    let (mut dropped, tree) = ProcessTree::spawn(&mut waiting()).unwrap();
    drop(tree);
    exit_of(&mut dropped);

    let (mut killed, tree) = ProcessTree::spawn(&mut waiting()).unwrap();
    tree.kill();
    assert_eq!(exit_of(&mut killed).code(), Some(1));

    let (mut released, tree) = ProcessTree::spawn(&mut waiting()).unwrap();
    tree.release();
    thread::sleep(Duration::from_millis(300));
    assert!(released.try_wait().unwrap().is_none());
    end(&mut released);
}

#[test]
fn lists_and_describes_its_processes() {
    let before = now_ms();
    let (mut root, tree) = ProcessTree::spawn(&mut waiting()).unwrap();
    let mut others = [waiting().spawn().unwrap(), waiting().spawn().unwrap()];
    for other in &others {
        join_job(&tree, other);
    }
    let pids = [root.id(), others[0].id(), others[1].id()];

    // With too little room at first, and with enough.
    for ids in [tree.ids_from(1), tree.ids()] {
        assert!(pids.iter().all(|pid| ids.contains(pid)), "{ids:?}");
        assert!(!ids.contains(&0), "{ids:?}");
    }
    let members = tree.members_now(&[]);
    assert!(pids.iter().all(|&pid| members.contains(&(pid, 0))));
    let processes = tree.processes(&[]);
    for pid in pids {
        let process = processes.iter().find(|p| p.pid == pid).unwrap();
        assert_eq!(process.parent, std::process::id());
        assert!(process.name.eq_ignore_ascii_case("cmd.exe"), "{process:?}");
        assert_eq!(process.ended_ms, None);
        assert_eq!(process.started_ms, unix_ms(process.stamp));
        // The two clocks may differ by a little.
        assert!((before - 1000..=now_ms() + 1000).contains(&process.started_ms));
    }
    let line = command_line(root.id()).unwrap();
    assert!(line.ends_with("\"set /p x=\""), "{line:?}");

    end(&mut root);
    let ended = tree.process(root.id()).unwrap();
    assert!(ended.ended_ms.unwrap() >= ended.started_ms);
    assert!(tree.processes(&[]).iter().all(|p| p.pid != root.id()));
    others.iter_mut().for_each(end);
}

#[test]
fn knows_nothing_of_processes_outside_the_tree() {
    let (mut child, tree) = ProcessTree::spawn(&mut waiting()).unwrap();
    assert!(tree.process(std::process::id()).is_none());
    // No process has the id 0 that can be opened.
    assert!(tree.process(0).is_none());
    assert_eq!(command_line(0), None);
    end(&mut child);
}

#[test]
fn counts_the_cpu_time_of_processes_that_have_ended() {
    let mut busy = Command::new("cmd");
    busy.args(["/d", "/c", "for /l %i in (1,1,200000) do @rem"]);
    let (mut child, tree) = ProcessTree::spawn(&mut busy).unwrap();
    assert!(exit_of(&mut child).success());
    assert!(tree.cpu_time(&[]).unwrap() > Duration::ZERO);
}

#[test]
fn starts_a_detached_process() {
    let dir = std::env::temp_dir().join(format!("rtq-sys-detached-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut command = Command::new("cmd");
    command
        .args(["/d", "/c", "echo done>done.txt"])
        .current_dir(&dir);
    spawn_detached(command).unwrap();
    let written = until(|| fs::read_to_string(dir.join("done.txt")).is_ok_and(|t| !t.is_empty()));
    // It may still hold the folder for a moment.
    until(|| fs::remove_dir_all(&dir).is_ok());
    assert!(written);
}

/// Runs itself again, as letting go of the handles would silence the other
/// tests of this process.
#[test]
fn lets_go_of_the_standard_handles() {
    const CHILD: &str = "RTQ_SYS_CLOSE_STD_HANDLES";
    if std::env::var_os(CHILD).is_some() {
        close_std_handles();
        let gone = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .into_iter()
            // SAFETY: only reads which handle the process uses for this.
            .all(|id| unsafe { GetStdHandle(id) }.is_null());
        std::process::exit(if gone { 7 } else { 8 });
    }
    let module = module_path!().split_once("::").unwrap().1;
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::lets_go_of_the_standard_handles"),
        ])
        .env(CHILD, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(7));
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Asks on a desktop that nobody sees, checks the window that appears and
/// presses one of its buttons.
fn answered(button: i32) -> bool {
    let name = format!("rtq-sys-test-{}-{button}", std::process::id());
    let title = wide(&name);
    let desktop_name = wide(&name);
    // SAFETY: the name ends with a zero, and nothing else is passed.
    let desktop = unsafe {
        CreateDesktopW(
            desktop_name.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            GENERIC_ALL,
            std::ptr::null(),
        )
    };
    assert!(!desktop.is_null());
    let desktop_address = desktop as usize;
    let enter = move || {
        // SAFETY: the desktop stays open until both threads are done.
        let ok = unsafe { SetThreadDesktop(desktop_address as _) };
        assert_ne!(ok, 0);
    };

    // Set when `confirm` has returned, so that no window is waited for.
    let answered = AtomicBool::new(false);
    let answer = thread::scope(|scope| {
        let asker = scope.spawn(|| {
            enter();
            let answer = confirm(&name, "A question from a test.");
            answered.store(true, Ordering::Relaxed);
            answer
        });
        let presser = scope.spawn(|| {
            enter();
            let mut window: HWND = std::ptr::null_mut();
            until(|| {
                // SAFETY: the title ends with a zero.
                window = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
                // SAFETY: a null or stale window is only reported as not visible.
                let shown = unsafe { IsWindowVisible(window) } != 0;
                shown || answered.load(Ordering::Relaxed)
            });
            // SAFETY: asks the window for its default button.
            let default = unsafe { SendMessageW(window, DM_GETDEFID, 0, 0) };
            // SAFETY: only reads the style of the window.
            let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) };
            // SAFETY: only looks for the icon of a message box.
            let icon = unsafe { GetDlgItem(window, 0x14) };
            // SAFETY: presses a button of the window.
            unsafe { PostMessageW(window, WM_COMMAND, button as usize, 0) };
            // A question that stays open would be waited for for ever.
            if !until(|| answered.load(Ordering::Relaxed)) {
                std::process::exit(101);
            }
            assert!(!window.is_null(), "no question appeared");
            assert_eq!(default as u32 & 0xFFFF, IDNO as u32);
            assert_ne!(style as u32 & WS_EX_TOPMOST, 0);
            assert!(icon.is_null(), "an icon makes a sound");
        });
        presser.join().unwrap();
        asker.join().unwrap()
    });
    // SAFETY: no thread is on it any more.
    unsafe { CloseDesktop(desktop) };
    answer
}

#[test]
fn asks_a_question_and_returns_the_answer() {
    assert!(answered(IDYES));
    assert!(!answered(IDNO));
}

#[test]
fn handles_messages_until_told_to_quit() {
    let mut calls = 0;
    run_message_loop(10, || {
        calls += 1;
        assert!(calls <= 3, "went on after it was told to quit");
        if calls == 3 {
            // SAFETY: tells this thread's own loop to end.
            unsafe { PostQuitMessage(0) };
        }
    });
    assert_eq!(calls, 3);
}
