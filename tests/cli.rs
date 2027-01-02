//! Runs the real program, each test with its own queue folder and no tray icon.

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::TestRunner;
use sha2::Digest;

struct Rtq {
    home: PathBuf,
}

impl Rtq {
    fn new(test: &str) -> Rtq {
        let home = std::env::temp_dir().join(format!("rtq-test-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // Any free port, and a fixed order unless a test changes it.
        std::fs::write(home.join("config.toml"), "web_port = 0\norder = \"fifo\"\n").unwrap();
        Rtq { home }
    }

    fn run(&self, args: &[&str]) -> Output {
        // Reads the output to its end, so this would hang if the background
        // process kept the pipes of the command that started it.
        self.command(args).output().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rtq"));
        command
            .args(args)
            .current_dir(&self.home)
            .env("RTQ_HOME", &self.home)
            .env("RTQ_NO_TRAY", "1");
        command
    }

    /// Runs with a reader of standard output that has already gone away, as
    /// `head` has once it has what it wants.
    fn unread(&self, args: &[&str]) -> Output {
        self.command(args).stdout(closed_pipe()).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "rtq {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn state(&self, id: &str) -> String {
        let json: serde_json::Value =
            serde_json::from_str(&self.ok(&["status", id, "--json"])).unwrap();
        json["state"].as_str().unwrap().to_string()
    }

    fn until(&self, id: &str, state: &str) {
        let started = Instant::now();
        while self.state(id) != state {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "task {id} never became {state}; it is {}",
                self.state(id)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Rtq {
    fn drop(&mut self) {
        self.run(&["stop", "--force", "--clear"]);
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn sleep_command(secs: u32) -> String {
    if cfg!(windows) {
        format!("ping -n {} 127.0.0.1 >nul", secs + 1)
    } else {
        format!("sleep {secs}")
    }
}

#[test]
fn run_passes_output_and_exit_code_through() {
    let rtq = Rtq::new("run");
    let out = rtq.run(&["run", "--shell", "echo hello from the task && exit 3"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stdout).contains("hello from the task"));
    let said = String::from_utf8_lossy(&out.stderr);
    let last = said.lines().last().unwrap();
    assert!(
        last.starts_with("rtq: task 1 failed (exit 3) after "),
        "{said}"
    );
    assert_eq!(rtq.state("1"), "failed");
}

#[test]
fn program_arguments_reach_the_program() {
    let rtq = Rtq::new("args");
    let program = env!("CARGO_BIN_EXE_rtq");
    let out = rtq.ok(&["run", "--", program, "--version"]);
    assert!(out.starts_with("rtq "), "{out}");
}

#[test]
fn list_ends_each_line_with_the_folder_and_branch() {
    let rtq = Rtq::new("list-folder");
    let repo = rtq.home.join("repo");
    let plain = rtq.home.join("plain");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
    let (repo, plain) = (repo.to_str().unwrap(), plain.to_str().unwrap());
    let command = sleep_command(30);

    let running = rtq.ok(&["submit", "--cwd", repo, "--shell", &command]);
    let waiting = rtq.ok(&["submit", "--cwd", plain, "--shell", &command]);
    rtq.until(&running, "running");
    let ends = |id: &str, end: &str| {
        let list = rtq.ok(&["list"]);
        let start = format!("#{id} ");
        let line = list.lines().find(|l| l.starts_with(&start)).unwrap();
        assert!(line.ends_with(end), "{list}");
    };
    ends(&running, &format!("  {repo} (feature/x)"));
    // Not in a repository, as long as the temporary folder is not in one.
    ends(&waiting, &format!("  {plain}"));

    // Finished tasks are listed the same way.
    rtq.ok(&["cancel", &waiting]);
    ends(&waiting, &format!("  {plain}"));
}

#[test]
fn a_program_that_does_not_exist_fails_with_a_reason() {
    let rtq = Rtq::new("missing");
    let out = rtq.run(&["run", "--", "no-such-program-rtq"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot find the program"));
}

#[test]
fn tasks_take_turns_and_can_be_cancelled() {
    let rtq = Rtq::new("turns");
    let first = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let second = rtq.ok(&["submit", "--shell", "echo second"]);
    let third = rtq.ok(&["submit", "--shell", "echo third"]);
    rtq.until(&first, "running");
    assert_eq!(rtq.state(&second), "queued");

    let timed_out = rtq.run(&["wait", &second, "--timeout", "1s"]);
    assert_eq!(timed_out.status.code(), Some(124));
    let said = String::from_utf8_lossy(&timed_out.stderr);
    let last = said.lines().rev().nth(1).unwrap();
    assert!(last.contains("queued at position 1"), "{said}");
    assert!(last.contains("expected to run unknown time"), "{said}");
    assert!(last.contains("waiting for "), "{said}");
    assert!(timed_out.stdout.is_empty());

    rtq.ok(&["cancel", &third]);
    assert_eq!(rtq.state(&third), "cancelled");
    rtq.ok(&["cancel", &first]);
    rtq.until(&first, "cancelled");
    rtq.ok(&["wait", &second]);
    assert_eq!(rtq.run(&["wait", &third]).status.code(), Some(125));
    assert_eq!(rtq.run(&["status", "99"]).status.code(), Some(127));
}

#[test]
fn wait_any_returns_when_the_first_of_the_tasks_finishes() {
    let rtq = Rtq::new("wait-any");
    let short = format!("{} && echo short done && exit 3", sleep_command(2));
    let first = rtq.ok(&["submit", "--shell", &short]);
    let second = rtq.ok(&["submit", "--shell", &sleep_command(30)]);

    // Given last, and not finished yet when the wait starts.
    let out = rtq.run(&["wait", &second, &first, "--any"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    assert!(
        said.contains(&format!("task {first} failed (exit 3)")),
        "{said}"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("short done"));
    assert_ne!(rtq.state(&second), "succeeded");

    let timed_out = rtq.run(&["wait", &second, "--any", "--timeout", "0"]);
    assert_eq!(timed_out.status.code(), Some(124));
    let said = String::from_utf8_lossy(&timed_out.stderr);
    assert!(
        said.contains(&format!("`rtq wait {second} --any`")),
        "{said}"
    );
}

#[test]
fn wait_for_several_tasks_returns_when_all_have_finished() {
    let rtq = Rtq::new("wait-all");
    let failing = format!("{} && echo one done && exit 3", sleep_command(1));
    let first = rtq.ok(&["submit", "--shell", &failing]);
    let second = rtq.ok(&["submit", "--shell", "echo two done"]);

    let out = rtq.run(&["wait", &second, &first]);
    let said = String::from_utf8_lossy(&out.stderr);
    let shown = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{said}");
    assert!(shown.contains("one done") && shown.contains("two done"));
    assert_eq!(rtq.state(&second), "succeeded");

    // The first one given that did not succeed decides the exit code.
    let third = rtq.ok(&["submit", "--shell", "exit 4"]);
    let out = rtq.run(&["wait", &second, &third, &first]);
    assert_eq!(out.status.code(), Some(4));
    rtq.ok(&["wait", &second, &second]);

    // A failure that is known already is not forgotten by a wait that goes on.
    let long = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let timed_out = rtq.run(&["wait", &first, &long, "--timeout", "1s"]);
    assert_eq!(timed_out.status.code(), Some(124));
    let said = String::from_utf8_lossy(&timed_out.stderr);
    assert!(
        said.contains(&format!("`rtq wait {first} {long}`")),
        "{said}"
    );

    // A number that does not exist is said at once, not after the others.
    let started = Instant::now();
    let unknown = rtq.run(&["wait", &long, "99"]);
    assert_eq!(unknown.status.code(), Some(127));
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// Stands between the commands and the background process of one queue, and
/// counts the connections made to it.
struct Between {
    connections: Arc<AtomicUsize>,
    /// Passes requests on as an older background process would read them, which
    /// knows nothing of the other tasks that a snapshot is asked for.
    older: Arc<AtomicBool>,
    /// Puts the real port back, so that the queue can be stopped even after
    /// this has failed.
    file: PathBuf,
    real: String,
}

impl Drop for Between {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.file, &self.real);
    }
}

impl Between {
    fn new(rtq: &Rtq) -> Between {
        let file = rtq.home.join("daemon.json");
        let real = std::fs::read_to_string(&file).unwrap();
        let mut info: serde_json::Value = serde_json::from_str(&real).unwrap();
        let daemon = u16::try_from(info["port"].as_u64().unwrap()).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        info["port"] = listener.local_addr().unwrap().port().into();
        std::fs::write(&file, info.to_string()).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let older = Arc::new(AtomicBool::new(false));
        let (count, strip) = (connections.clone(), older.clone());
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let mut line = String::new();
                BufReader::new(&client).read_line(&mut line).unwrap();
                let mut request: serde_json::Value = serde_json::from_str(&line).unwrap();
                if strip.load(Ordering::SeqCst)
                    && let Some(asked) = request
                        .pointer_mut("/request/Snapshot")
                        .and_then(serde_json::Value::as_object_mut)
                {
                    asked.remove("more");
                }
                let mut daemon = TcpStream::connect((Ipv4Addr::LOCALHOST, daemon)).unwrap();
                writeln!(daemon, "{request}").unwrap();
                std::io::copy(&mut daemon, &mut &client).unwrap();
            }
        });
        Between {
            connections,
            older,
            file,
            real,
        }
    }
}

/// A reader that keeps only the end of what `wait` prints, with both streams
/// joined, still learns how each task went.
#[test]
fn a_repeated_command_is_run_that_often_and_says_how_many_runs_passed() {
    let rtq = Rtq::new("repeat");
    let line = "echo again&& exit 3";
    let out = rtq.run(&["run", "--repeat", "3", "--shell", line]);
    assert_eq!(out.status.code(), Some(3));
    let said = String::from_utf8_lossy(&out.stderr);
    let last = said.lines().last().unwrap();
    assert!(last.ends_with(": 0 of 3 runs passed"), "{said}");
    assert!(rtq.ok(&["status", "1"]).contains("0 of 3 runs passed"));
    let log = rtq.ok(&["logs", "1"]);
    assert_eq!(
        log.lines().filter(|l| l.trim() == "again").count(),
        3,
        "{log}"
    );

    // Added again, it runs as often.
    let again = rtq.ok(&["resubmit", "1", "--shell", "echo fine"]);
    rtq.ok(&["wait", &again]);
    assert!(rtq.ok(&["status", &again]).contains("3 of 3 runs passed"));

    let none = rtq.run(&["submit", "--repeat", "0", "--shell", line]);
    assert!(!none.status.success());
}

#[test]
fn a_wait_ends_with_how_each_task_went() {
    let rtq = Rtq::new("wait-verdict");
    let succeeded = rtq.ok(&["submit", "--shell", "echo one"]);
    let failed = rtq.ok(&["submit", "--shell", "echo two&& exit 3"]);
    rtq.run(&["wait", &succeeded, &failed]);
    let running = rtq.ok(&["submit", "--shell", &sleep_command(600)]);
    let cancelled = rtq.ok(&["submit", "--shell", "echo never"]);
    rtq.ok(&["cancel", &cancelled]);
    rtq.ok(&["cancel", &running]);
    rtq.until(&running, "cancelled");
    let tasks = [
        (succeeded, "succeeded (exit 0) after ", 0),
        (failed, "failed (exit 3) after ", 3),
        (cancelled, "cancelled", 125),
    ];
    let joined = rtq.home.join("joined");

    let waited = (
        proptest::collection::vec(0..tasks.len(), 1..6),
        select(vec![None, Some("0"), Some("1")]),
        any::<bool>(),
        any::<bool>(),
    );
    // Each case starts a program, so fewer are tried than usual. Nowhere to keep
    // a failing case, as above.
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(32)
    };
    TestRunner::new(config)
        .run(&waited, |(waited, tail, follow, any)| {
            let mut args = vec!["wait"];
            args.extend(waited.iter().map(|&i| tasks[i].0.as_str()));
            if let Some(lines) = tail {
                args.extend(["--tail", lines]);
            }
            args.extend(follow.then_some("--follow"));
            args.extend(any.then_some("--any"));
            let file = std::fs::File::create(&joined).unwrap();
            let status = rtq
                .command(&args)
                .stdout(file.try_clone().unwrap())
                .stderr(file)
                .status()
                .unwrap();
            let said = std::fs::read_to_string(&joined).unwrap();

            // In the order given and each once; only the first with `--any`.
            let mut told: Vec<usize> = Vec::new();
            for &i in &waited {
                if !told.contains(&i) {
                    told.push(i);
                }
            }
            if any {
                told.truncate(1);
            }
            let lines: Vec<&str> = said.lines().collect();
            prop_assert!(lines.len() > told.len(), "{}", said);
            let end = &lines[lines.len() - told.len()..];
            for (line, &i) in end.iter().zip(&told) {
                let (id, verdict, _) = &tasks[i];
                let start = format!("rtq: task {id} {verdict}");
                prop_assert!(line.starts_with(&start), "{}", said);
            }
            let code = told.iter().map(|&i| tasks[i].2).find(|&c| c != 0);
            prop_assert_eq!(status.code(), Some(code.unwrap_or(0)), "{}", said);
            Ok(())
        })
        .unwrap();
}

/// Every pass of a wait opens new connections, and each port stays taken for a
/// while after, so their number must not grow with the number of tasks.
#[test]
fn a_wait_asks_for_all_its_tasks_at_once() {
    let rtq = Rtq::new("wait-connections");
    let good = rtq.ok(&["submit", "--shell", "echo one"]);
    let bad = rtq.ok(&["submit", "--shell", "exit 3"]);
    rtq.run(&["wait", &good, &bad]);
    let running = rtq.ok(&["submit", "--shell", &sleep_command(600)]);
    rtq.until(&running, "running");
    let mut ids = vec![good.clone(), bad.clone(), running];
    for _ in 0..3 {
        ids.push(rtq.ok(&["submit", "--shell", "echo later"]));
    }
    let between = Between::new(&rtq);

    let waited = (proptest::collection::vec(select(ids), 1..10), any::<bool>());
    // Each case starts a program, so fewer are tried than usual.
    // Nowhere to keep a failing case: this file is not in the folder of a crate
    // that proptest looks for.
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(48)
    };
    TestRunner::new(config)
        .run(&waited, |(waited, older)| {
            between.older.store(older, Ordering::SeqCst);
            between.connections.store(0, Ordering::SeqCst);
            let mut args = vec!["wait", "--timeout", "0"];
            args.extend(waited.iter().map(String::as_str));
            // A timeout of nothing makes it one pass.
            let out = rtq.run(&args);
            let opened = between.connections.load(Ordering::SeqCst);
            let said = String::from_utf8_lossy(&out.stderr);

            let mut once: Vec<&String> = Vec::new();
            for id in &waited {
                if !once.contains(&id) {
                    once.push(id);
                }
            }
            for id in &once {
                prop_assert!(said.contains(&format!("rtq: task {id} ")), "{}", said);
            }
            let ended = |id: &String| *id == good || *id == bad;
            let code = if !once.iter().all(|id| ended(id)) {
                124
            } else if once.contains(&&bad) {
                3
            } else {
                0
            };
            prop_assert_eq!(out.status.code(), Some(code), "{}", said);
            // One to see that rtq is there and one to ask. An older one is also
            // asked for each ended task that it left out, once.
            let alone = once.iter().skip(1).filter(|id| ended(id)).count();
            prop_assert_eq!(opened, 2 + if older { alone } else { 0 });
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_timed_out_wait_shows_how_far_a_running_task_has_got() {
    let rtq = Rtq::new("progress");
    // Ends on a blank line, which says nothing about how far it has got.
    let blank = if cfg!(windows) { "echo." } else { "echo" };
    let command = format!(
        "echo one&& echo two&& echo three&& {blank}&& {}",
        sleep_command(30)
    );
    let id = rtq.ok(&["submit", "--estimate", "5m", "--shell", &command]);
    let started = Instant::now();
    while !rtq.ok(&["logs", &id]).contains("three") {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(100));
    }

    let timed_out = rtq.run(&["wait", &id, "--timeout", "1s"]);
    assert_eq!(timed_out.status.code(), Some(124));
    let said = String::from_utf8_lossy(&timed_out.stderr);
    let last = said.lines().rev().nth(1).unwrap();
    assert!(last.contains("running for "), "{said}");
    assert!(last.contains(" of 5m 00s (guess)"), "{said}");
    let shown = String::from_utf8_lossy(&timed_out.stdout);
    let lines: Vec<&str> = shown.lines().map(str::trim).collect();
    assert_eq!(lines, ["two", "three"]);

    let none = rtq.run(&["wait", &id, "--timeout", "0", "--tail", "0"]);
    assert_eq!(none.status.code(), Some(124));
    assert!(none.stdout.is_empty());
}

#[test]
fn cancel_ends_the_processes_a_task_started() {
    let rtq = Rtq::new("tree");
    let marker = rtq.home.join("marker");
    // A shell inside the shell, which would write a file if left alive.
    let inner = if cfg!(windows) {
        format!("cmd /d /c \"{} && echo x> marker\"", sleep_command(4))
    } else {
        format!("sh -c '{} && touch marker'", sleep_command(4))
    };
    let id = rtq.ok(&["submit", "--shell", &inner]);
    rtq.until(&id, "running");
    std::thread::sleep(Duration::from_secs(1));
    rtq.ok(&["cancel", &id]);
    rtq.until(&id, "cancelled");
    std::thread::sleep(Duration::from_secs(5));
    assert!(!marker.exists());
}

#[test]
fn history_gives_the_next_estimate_and_survives_a_restart() {
    let rtq = Rtq::new("history");
    let command = sleep_command(1);
    rtq.ok(&["run", "--shell", &command]);
    rtq.ok(&["stop", "--yes"]);
    assert!(rtq.ok(&["list"]).contains("rtq is not running"));

    rtq.ok(&["run", "--shell", &command]);
    let json: serde_json::Value =
        serde_json::from_str(&rtq.ok(&["status", "2", "--json"])).unwrap();
    assert_eq!(json["source"], "history");
    assert!(json["expected_secs"].as_u64().unwrap() >= 1);
    // The environment is not kept once a task is done.
    let saved = std::fs::read_to_string(rtq.home.join("tasks/2/task.json")).unwrap();
    assert!(saved.contains("\"env\": null"), "{saved}");
}

#[test]
fn a_low_priority_task_starts_after_a_normal_one_added_later() {
    let rtq = Rtq::new("low-priority");
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&blocker, "running");
    let command = sleep_command(1);
    let low = rtq.ok(&["submit", "--priority", "low", "--shell", &command]);
    let normal = rtq.ok(&["submit", "--shell", &command]);

    let said = rtq.ok(&["status", &low]);
    assert!(said.contains("queued at position 2,"), "{said}");
    assert!(said.contains(", low priority"), "{said}");
    assert!(said.contains("priority: low"), "{said}");

    // Resubmitting keeps it, unless it is said otherwise.
    let again = rtq.ok(&["resubmit", &low]);
    let view: serde_json::Value =
        serde_json::from_str(&rtq.ok(&["status", &again, "--json"])).unwrap();
    assert_eq!(view["priority"], "low");

    rtq.ok(&["cancel", &blocker]);
    rtq.ok(&["wait", &again]);
    let started = |id: &str| -> u64 {
        let view: serde_json::Value =
            serde_json::from_str(&rtq.ok(&["status", id, "--json"])).unwrap();
        view["started_ms"].as_u64().unwrap()
    };
    assert!(started(&normal) < started(&again));
}

#[test]
fn rtqs_own_estimate_is_kept_from_when_the_task_was_added() {
    let rtq = Rtq::new("own-estimate");
    let command = sleep_command(1);
    let add = || rtq.ok(&["submit", "--estimate", "5m", "--shell", &command]);
    let status = |id: &str| -> serde_json::Value {
        serde_json::from_str(&rtq.ok(&["status", id, "--json"])).unwrap()
    };

    let first = add();
    rtq.ok(&["wait", &first]);
    // Its own run is in the history by now, and must not count.
    assert!(status(&first)["own_estimates"]["history_secs"].is_null());
    let said = rtq.ok(&["status", &first]);
    assert!(said.contains("--estimate:     5m 00s"), "{said}");
    assert!(said.contains("rtq's estimate: unknown"), "{said}");

    let second = add();
    rtq.ok(&["wait", &second]);
    let view = status(&second);
    assert!(view["own_estimates"]["history_secs"].as_u64().unwrap() >= 1);
    assert_eq!(view["expected_secs"], 300);
    assert_eq!(view["source"], "guess");
    let said = rtq.ok(&["status", &second]);
    assert!(said.contains("(history)"), "{said}");
}

#[test]
fn the_web_page_answers_local_names_only() {
    let rtq = Rtq::new("web");
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |host: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/queue HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let good = get(address);
    assert!(good.starts_with("HTTP/1.1 200"), "{good}");
    assert!(good.contains("\"waiting\""));
    // An open page learns a changed refresh time with the queue.
    assert!(good.contains("\"refresh_secs\":30"), "{good}");
    rtq.ok(&["config", "set", "web_refresh_secs", "5"]);
    let changed = get(address);
    assert!(changed.contains("\"refresh_secs\":5"), "{changed}");
    assert!(get("attacker.example").starts_with("HTTP/1.1 403"));
}

#[test]
fn a_changed_port_is_said_to_need_a_restart() {
    let rtq = Rtq::new("restart-pending");
    // Nothing runs yet, so the next start reads the value.
    assert!(
        !rtq.ok(&["config", "set", "web_port", "0"])
            .contains("Restart needed")
    );
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let queue = || {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/queue HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    assert!(queue().contains("\"restart_pending\":[]"));

    let said = rtq.ok(&["config", "set", "web_port", "8765"]);
    let last = said.lines().last().unwrap();
    assert!(
        last.starts_with("# Restart needed to apply: web_port."),
        "{said}"
    );
    assert!(queue().contains("\"restart_pending\":[\"web_port\"]"));

    // Back to the value in use, so there is nothing to wait for.
    let said = rtq.ok(&["config", "set", "web_port", "0"]);
    assert!(!said.contains("Restart needed"), "{said}");
    assert!(queue().contains("\"restart_pending\":[]"));
}

#[test]
fn only_the_page_itself_can_change_settings() {
    let rtq = Rtq::new("settings");
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let post = |origin: &str, kind: &str, body: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "POST /api/settings HTTP/1.1\r\nHost: {address}\r\nOrigin: {origin}\r\n\
             Content-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let own = format!("http://{address}");
    let change = r#"{"key":"order","value":"shortest"}"#;
    let json = "application/json";
    assert!(post("http://attacker.example", json, change).starts_with("HTTP/1.1 403"));
    assert!(post(&own, "text/plain", change).starts_with("HTTP/1.1 403"));
    assert!(rtq.ok(&["config"]).contains("order = \"fifo\""));

    let saved = post(&own, json, change);
    assert!(saved.starts_with("HTTP/1.1 200"), "{saved}");
    assert!(rtq.ok(&["config"]).contains("order = \"shortest\""));
    let bad = post(&own, json, r#"{"key":"aging","value":"-1"}"#);
    assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
}

#[test]
fn a_relative_rtq_home_is_one_queue_for_every_process() {
    let rtq = Rtq::new("relative-home");
    let name = rtq.home.file_name().unwrap();
    let out = rtq
        .command(&["run", "--shell", "echo done"])
        .current_dir(rtq.home.parent().unwrap())
        .env("RTQ_HOME", name)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Found by its full path too.
    assert_eq!(rtq.state("1"), "succeeded");
}

/// The settings page says where each setting about files acts. Whatever the
/// queue's folder is called, and also when `RTQ_HOME` is relative, those are the
/// full paths of what rtq writes there.
#[test]
fn settings_show_where_their_files_are() {
    let folder =
        proptest::collection::vec(select(&["a", "B", " ", "é", "-", "_", "(", "'"][..]), 0..8)
            .prop_map(|pieces| format!("q{}q", pieces.concat()));
    // Each case starts a background process, so few are tried.
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(8)
    };
    let outer = Rtq::new("setting-paths");
    TestRunner::new(config)
        .run(&(folder, any::<bool>()), |(folder, relative)| {
            let rtq = Rtq {
                home: outer.home.join(folder),
            };
            std::fs::create_dir_all(&rtq.home).unwrap();
            std::fs::write(rtq.home.join("config.toml"), "web_port = 0\n").unwrap();
            let command = |args: &[&str]| {
                let mut command = rtq.command(args);
                if relative {
                    // The background process takes the folder of the command
                    // that starts it, so one level up reaches the same queue.
                    command
                        .current_dir(&outer.home)
                        .env("RTQ_HOME", rtq.home.file_name().unwrap());
                }
                command.output().unwrap()
            };
            prop_assert!(command(&["run", "--shell", "echo done"]).status.success());
            let url = command(&["web", "--print"]);
            let url = String::from_utf8_lossy(&url.stdout);
            let address = url
                .trim()
                .trim_start_matches("http://")
                .trim_end_matches('/');
            let mut stream = TcpStream::connect(address).unwrap();
            write!(
                stream,
                "GET /api/settings HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            let body = answer.split_once("\r\n\r\n").unwrap().1;
            let settings: Vec<serde_json::Value> = serde_json::from_str(body).unwrap();

            let mut shown = 0;
            for setting in &settings {
                let key = setting["key"].as_str().unwrap();
                let expected: &[&str] = match key {
                    "web_log_mb" => &["tasks/<id>/output.log"],
                    "keep_logs_gb" => &["tasks"],
                    "keep_history" => &["history.jsonl", "parts.jsonl"],
                    "rtq_log_mb" | "rtq_log_keep" => &["logs"],
                    _ => &[],
                };
                let paths: Vec<PathBuf> = setting["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|path| PathBuf::from(path.as_str().unwrap()))
                    .collect();
                prop_assert_eq!(paths.len(), expected.len(), "{}", key);
                for (path, end) in paths.iter().zip(expected) {
                    shown += 1;
                    prop_assert!(path.is_absolute(), "{}", path.display());
                    prop_assert!(path.ends_with(end), "{}", path.display());
                    // It is this queue's, and it is really there. Parts are only
                    // recorded for scripts, so their file may not be.
                    let real = PathBuf::from(path.to_str().unwrap().replace("<id>", "1"));
                    if *end != "parts.jsonl" {
                        prop_assert!(real.exists(), "{}", real.display());
                    }
                    let parent = real
                        .ancestors()
                        .nth(Path::new(end).components().count())
                        .unwrap();
                    prop_assert_eq!(
                        parent.canonicalize().unwrap(),
                        rtq.home.canonicalize().unwrap()
                    );
                }
            }
            prop_assert_eq!(shown, 6);
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_web_page_keeps_every_finished_task_and_its_log() {
    let rtq = Rtq::new("logs");
    for n in 1..=32 {
        // Characters the shell would act on unless escaped.
        let line = if cfg!(windows) {
            format!("echo output-of-{n} ^& ^<b^>")
        } else {
            format!("echo 'output-of-{n} & <b>'")
        };
        rtq.ok(&["submit", "--shell", &line]);
    }
    rtq.ok(&["wait", "32"]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |path: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let queue = get("/api/queue");
    assert!(queue.contains("\"finished_total\":32"), "{queue}");
    // The page and `--version` give the same version, commit and all.
    let printed = rtq.ok(&["--version"]);
    let version = printed.trim().strip_prefix("rtq ").unwrap();
    assert!(version.starts_with(env!("CARGO_PKG_VERSION")), "{version}");
    if std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".git")
        .exists()
    {
        assert!(version.ends_with(')'), "no commit in {version}");
    }
    let shown = format!("\"version\":\"{version}\"");
    assert!(queue.contains(&shown), "{queue}");
    // The oldest task is past what the queue answer lists, but not this one.
    assert!(get("/api/finished").contains("output-of-1 "));
    let log = get("/log/1");
    assert!(log.starts_with("HTTP/1.1 200"), "{log}");
    assert!(log.contains("Content-Type: text/plain"), "{log}");
    assert!(log.contains("nosniff"), "{log}");
    assert!(log.contains("output-of-1"), "{log}");
    assert!(get("/log/99").starts_with("HTTP/1.1 404"));
    let task = get("/api/task/1");
    assert!(task.contains("\"state\":\"succeeded\""), "{task}");
    assert!(get("/api/task/99").starts_with("HTTP/1.1 404"));
    // Past the first bytes, and past the end.
    assert!(!get("/log/1?from=7").contains("output-of-1"));
    assert!(get("/log/1?from=7").contains("of-1"));
    assert!(get("/log/1?from=999999").starts_with("HTTP/1.1 200"));
    assert!(get("/log/../daemon.json").starts_with("HTTP/1.1 404"));
}

#[test]
fn the_web_page_gets_only_the_end_of_a_long_log() {
    let rtq = Rtq::new("log-end");
    let file = rtq.home.join("long.txt");
    let long: String = (1..=2000).map(|n| format!("line-{n:05}\n")).collect();
    std::fs::write(&file, long).unwrap();
    let show = if cfg!(windows) { "type" } else { "cat" };
    rtq.ok(&["run", "--shell", &format!("{show} long.txt")]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |path: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let page = "/log/1?from=0&end=1";
    // The default limit is far above this log.
    let whole = get(page);
    assert!(whole.contains("X-Log-Start: 0"), "{whole}");
    assert!(whole.contains("X-Log-Limit: 5242880"), "{whole}");
    assert!(whole.contains("line-00001"), "{whole}");

    rtq.ok(&["config", "set", "web_log_mb", "0.001"]);
    let end = get(page);
    assert!(end.contains("X-Log-Limit: 1048"), "{end}");
    assert!(end.contains("line-02000"), "{end}");
    assert!(!end.contains("line-00001"), "{end}");
    let body = end.split_once("\r\n\r\n").unwrap().1;
    assert!(body.len() <= 1048 && body.starts_with("line-"), "{body}");
    // Opening the log on its own and `rtq logs` still give all of it.
    assert!(get("/log/1").contains("line-00001"));
    assert!(rtq.ok(&["logs", "1"]).contains("line-00001"));

    rtq.ok(&["config", "set", "web_log_mb", "0"]);
    assert!(get(page).contains("line-00001"));
}

#[test]
fn the_script_of_a_task_is_kept_as_it_was_when_it_started() {
    let rtq = Rtq::new("script");
    let (name, command) = if cfg!(windows) {
        ("job.cmd", ["cmd", "/c", ".\\job.cmd"])
    } else {
        ("job.sh", ["sh", "-e", "job.sh"])
    };
    let file = rtq.home.join(name);
    let inner = rtq.home.join(format!("inner-{name}"));
    // Some shells are set not to look for a program in the current folder.
    let call = if cfg!(windows) { "call .\\" } else { "sh ./" };
    let calling = |version: &str| format!("echo {version}\n{call}inner-{name}\n");
    std::fs::write(&inner, "echo called-script\n").unwrap();
    std::fs::write(&file, calling("first-version")).unwrap();
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let id = rtq.ok(&["submit", "--", command[0], command[1], command[2]]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let script = || {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/script/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };

    // While the task waits, the file as it is now.
    assert!(script().contains("first-version"), "{}", script());
    std::fs::write(&file, calling("second-version")).unwrap();
    assert!(script().contains("second-version"), "{}", script());
    assert!(script().contains("\"as_now\":true"), "{}", script());

    rtq.ok(&["cancel", &blocker]);
    rtq.ok(&["wait", &id]);
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_file(&inner).unwrap();
    assert!(script().contains("second-version"), "{}", script());
    assert!(script().contains("called-script"), "{}", script());
    assert!(script().contains("\"as_now\":false"), "{}", script());
    let copy = rtq.home.join("tasks").join(&id).join("script.json");
    assert!(copy.is_file());
}

#[test]
fn the_script_of_an_estimator_can_be_read_in_the_view_of_its_task() {
    let rtq = Rtq::new("estimator-script");
    let (name, text, line) = if cfg!(windows) {
        ("guess.cmd", "@echo 75\n", "call .\\guess.cmd")
    } else {
        ("guess.sh", "echo 75\n", "sh guess.sh")
    };
    std::fs::write(rtq.home.join(name), text).unwrap();
    let id = rtq.ok(&["submit", "--estimator-shell", line, "--shell", "echo hi"]);
    std::fs::remove_file(rtq.home.join(name)).unwrap();
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET /api/estimator-script/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.contains("echo 75"), "{answer}");
    assert!(answer.contains("\"as_now\":false"), "{answer}");
}

#[test]
fn the_env_file_of_a_task_is_kept_without_comments_and_secrets() {
    let rtq = Rtq::new("env-file-view");
    let file = rtq.home.join("build.env");
    write_env(
        &file,
        "# MY_TOKEN=in-comment\nPLAIN=first\nMY_TOKEN=file-hidden\nOVERRIDDEN=from-file\n",
    );
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let id = rtq.ok(&[
        "submit",
        "--env-file",
        "build.env",
        "--secret-env",
        "OVERRIDDEN=typed-hidden",
        "--shell",
        "echo",
    ]);
    // Later changes do not reach the task.
    write_env(&file, "PLAIN=second\n");

    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let shown = |id: &str| -> serde_json::Value {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/env-file/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        serde_json::from_str(body).unwrap()
    };
    let text = "PLAIN=first\nMY_TOKEN=****\nOVERRIDDEN=****\n";
    assert_eq!(shown(&id)["text"], text);
    assert!(shown(&id)["path"].as_str().unwrap().ends_with("build.env"));
    assert!(shown(&blocker).is_null());

    // Run again, it keeps the copy rather than reading the file.
    let again = rtq.ok(&["resubmit", &id, "--secret-env", "PLAIN=now-hidden"]);
    assert_eq!(
        shown(&again)["text"],
        "PLAIN=****\nMY_TOKEN=****\nOVERRIDDEN=****\n"
    );
    assert_eq!(shown(&id)["text"], text);

    // A named file is shown in its place.
    let named = rtq.ok(&["resubmit", &again, "--env-file", "build.env"]);
    assert_eq!(shown(&named)["text"], "PLAIN=second\n");

    let tasks = rtq.home.join("tasks").join(&id);
    let kept = std::fs::read_to_string(tasks.join("env_file.json")).unwrap();
    let saved = std::fs::read_to_string(tasks.join("task.json")).unwrap();
    for hidden in ["in-comment", "file-hidden"] {
        assert!(
            !kept.contains(hidden) && !saved.contains(hidden),
            "{hidden}"
        );
    }
    assert!(!saved.contains("\"env_file\""), "{saved}");
    rtq.ok(&["cancel", &blocker]);
}

#[test]
fn the_processes_of_a_task_are_kept_as_a_tree() {
    let rtq = Rtq::new("processes");
    // A shell inside the shell, which runs long enough to be seen.
    let inner = if cfg!(windows) {
        format!("cmd /d /c \"{}\"", sleep_command(3))
    } else {
        format!("sh -c '{}; true'", sleep_command(3))
    };
    let id = rtq.ok(&["submit", "--shell", &inner]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |query: &str| -> serde_json::Value {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/processes/{id}{query} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let tree = || get("");
    let sleeper = if cfg!(windows) { "ping" } else { "sleep" };
    // The place of the sleeping program and of the two shells above it.
    let chain = |tree: &serde_json::Value| -> Option<Vec<serde_json::Value>> {
        let all = tree["processes"].as_array()?;
        let mut entry = all.iter().find(|p| {
            p["name"]
                .as_str()
                .is_some_and(|name| name.to_lowercase().starts_with(sleeper))
        })?;
        let mut chain = vec![entry.clone()];
        while let Some(parent) = entry["parent"].as_u64() {
            entry = &all[parent as usize];
            chain.push(entry.clone());
        }
        Some(chain)
    };

    // While it runs.
    let started = Instant::now();
    while chain(&tree()).is_none() {
        assert!(started.elapsed() < Duration::from_secs(10), "{}", tree());
        std::thread::sleep(Duration::from_millis(100));
    }

    rtq.ok(&["wait", &id]);
    let kept = tree();
    let chain = chain(&kept).unwrap();
    assert!(chain.len() >= 3, "{kept}");
    for process in &chain {
        assert!(!process["command"].as_str().unwrap().is_empty(), "{kept}");
        assert!(process["ended_ms"].is_u64(), "{kept}");
        assert_eq!(process["left_running"], false, "{kept}");
    }
    assert!(chain.last().unwrap()["parent"].is_null(), "{kept}");
    // The page asks for the parts it shows.
    let shown = get("?show=r.0");
    assert_eq!(shown["total"], kept["processes"].as_array().unwrap().len());
    assert_eq!(shown["levels"][0]["processes"][0]["at"], 0, "{shown}");
    assert!(
        rtq.home
            .join("tasks")
            .join(&id)
            .join("processes.json")
            .is_file()
    );
}

#[test]
fn what_a_task_used_is_measured_and_kept() {
    let rtq = Rtq::new("usage");
    // A shell that only counts, so that it keeps one processor busy.
    let busy = if cfg!(windows) {
        "for /l %i in (1,0,2) do @rem"
    } else {
        "while :; do :; done"
    };
    let id = rtq.ok(&["submit", "--shell", busy]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let usage = || -> serde_json::Value {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/usage/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    };

    // It grows while the task runs.
    let started = Instant::now();
    while usage()["times"].as_array().is_none_or(|t| t.len() < 2) {
        assert!(started.elapsed() < Duration::from_secs(30), "{}", usage());
        std::thread::sleep(Duration::from_millis(200));
    }
    rtq.ok(&["cancel", &id]);
    rtq.until(&id, "cancelled");

    let kept = usage();
    let points = kept["times"].as_array().unwrap().len();
    for measure in ["cpu", "memory"] {
        assert_eq!(
            kept[measure]["points"].as_array().unwrap().len(),
            points,
            "{kept}"
        );
        assert!(kept[measure]["average"].as_f64().unwrap() > 0.0, "{kept}");
        assert!(
            kept[measure]["max"].as_f64() >= kept[measure]["average"].as_f64(),
            "{kept}"
        );
    }
    // Loosely, as the machine may be busy with other things.
    assert!(kept["cpu"]["max"].as_f64().unwrap() > 0.2, "{kept}");
    assert!(
        rtq.home
            .join("tasks")
            .join(&id)
            .join("usage.json")
            .is_file()
    );
}

#[test]
fn the_view_of_one_task_lists_the_variables_that_rtq_and_its_scripts_change_or_use() {
    let rtq = Rtq::new("variables");
    let (name, script, other, called) = if cfg!(windows) {
        (
            "a.cmd",
            "@echo %NAMED%\r\n@set TWICE=first\r\n@call b.cmd\r\n@set TWICE=last\r\n",
            "b.cmd",
            "@set TWICE=called\r\n",
        )
    } else {
        (
            "a.sh",
            "echo \"$NAMED\"\nexport TWICE=first\n. ./b.sh\nexport TWICE=last\n",
            "b.sh",
            "export TWICE=called\n",
        )
    };
    std::fs::write(rtq.home.join(name), script).unwrap();
    std::fs::write(rtq.home.join(other), called).unwrap();
    let runner: &[&str] = if cfg!(windows) {
        &["cmd", "/c"]
    } else {
        &["sh"]
    };
    let mut args = vec!["submit", "--env", "GIVEN=a", "--secret-env", "HUSH=b", "--"];
    args.extend(runner);
    // By its path: `cmd` may be set not to look in the current folder.
    let path = rtq.home.join(name).display().to_string();
    args.push(&path);
    let out = rtq
        .command(&args)
        .current_dir(&rtq.home)
        .env("NAMED", "seen-value")
        .env("UNUSED", "other")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    rtq.ok(&["wait", &id]);

    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET /api/task/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let task: serde_json::Value =
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    let variables = task["variables"].as_array().unwrap();
    let names: Vec<&str> = variables
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["GIVEN", "HUSH", "NAMED", "TWICE"]);
    let values = |at: usize| -> Vec<&str> {
        let changes = variables[at]["changes"].as_array().unwrap();
        changes
            .iter()
            .map(|c| c["value"].as_str().unwrap())
            .collect()
    };
    assert_eq!(values(0), ["a"]);
    assert_eq!(values(1), ["****"]);
    assert_eq!(values(3), ["first", "called", "last"]);
    assert_eq!(variables[2]["used"].as_array().unwrap().len(), 1);
}

/// Runs real shells, as what they start and how the system writes its command
/// line is what the graph goes by. Each script pings or sleeps for its own
/// length, so that no two run the same program.
#[test]
fn the_graph_of_a_task_shows_which_scripts_ran() {
    let rtq = Rtq::new("graph");
    let file = |name: &str, text: &str| std::fs::write(rtq.home.join(name), text).unwrap();
    let wait = |secs: u32| {
        if cfg!(windows) {
            format!("ping -n {} 127.0.0.1 >{}\n", secs + 1, "$null")
        } else {
            format!("sleep {secs}\n")
        }
    };
    // Each script, and whether it is guessed; `None` for one that never runs.
    let (command, scripts): (_, &[(&str, Option<bool>)]) = if cfg!(windows) {
        let batch = |secs: u32| format!("@ping -n {} 127.0.0.1 >nul\n", secs + 1);
        file(
            "job.cmd",
            "@call .\\called.cmd\n\
             @cmd /d /c .\\new.cmd\n\
             @powershell -NoProfile -ExecutionPolicy Bypass -File .\\tool.ps1\n\
             @goto :eof\n\
             @call .\\never.cmd\n",
        );
        file("called.cmd", &batch(1));
        file("new.cmd", &batch(2));
        file("tool.ps1", ". .\\dot.ps1\n& .\\named.cmd\n");
        file("dot.ps1", &wait(3));
        file("named.cmd", &batch(4));
        file("never.cmd", &batch(5));
        (
            ["cmd", "/c", ".\\job.cmd"],
            &[
                ("job.cmd", Some(false)),
                ("called.cmd", Some(true)),
                ("new.cmd", Some(false)),
                ("tool.ps1", Some(false)),
                ("dot.ps1", Some(true)),
                ("named.cmd", Some(false)),
                ("never.cmd", None),
            ],
        )
    } else {
        file(
            "job.sh",
            ". ./sourced.sh\nsh ./new.sh\n./direct.sh\nbash ./other.sh\nexit 0\n. ./never.sh\n",
        );
        file("sourced.sh", &wait(1));
        // A last command of its own could take the place of the shell.
        file("new.sh", &format!("{}:\n", wait(2)));
        file("direct.sh", &format!("#!/bin/sh\n{}:\n", wait(3)));
        file("other.sh", &format!("{}:\n", wait(4)));
        file("never.sh", &wait(5));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let run = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(rtq.home.join("direct.sh"), run).unwrap();
        }
        (
            ["sh", "-e", "job.sh"],
            &[
                ("job.sh", Some(false)),
                ("sourced.sh", Some(true)),
                ("new.sh", Some(false)),
                ("direct.sh", Some(false)),
                ("other.sh", Some(false)),
                ("never.sh", None),
            ],
        )
    };
    let id = rtq.ok(&["submit", "--", command[0], command[1], command[2]]);
    rtq.ok(&["wait", &id]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |what: &str| -> serde_json::Value {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/{what}/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let graph = get("graph");
    let processes = get("processes");
    let nodes = graph["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), scripts.len(), "{graph}");
    for (name, guessed) in scripts {
        let node = nodes
            .iter()
            .find(|n| n["path"].as_str().unwrap().ends_with(name))
            .unwrap_or_else(|| panic!("no {name} in {graph}"));
        let state = if guessed.is_some() { "done" } else { "skipped" };
        assert_eq!(node["state"], state, "{name}: {graph}\n{processes}");
        assert_eq!(
            node["guessed"],
            guessed.unwrap_or(false),
            "{name}: {graph}\n{processes}"
        );
    }
}

/// A real shell runs the chain, as the graph goes by what it starts.
#[test]
fn a_chain_of_commands_has_a_box_for_each() {
    let rtq = Rtq::new("chain");
    // The one that fails lasts a while off Windows, where a process that is
    // soon over can be missed.
    let (line, script, text) = if cfg!(windows) {
        (
            "ping -n 2 127.0.0.1 >nul && echo x && call .\\sub.cmd && cmd /d /c exit 3 \
             && ping -n 4 127.0.0.1 >nul",
            "sub.cmd",
            "@ping -n 3 127.0.0.1 >nul\n",
        )
    } else {
        (
            "sleep 1 && echo x && sh ./sub.sh && sh -c 'sleep 1.5; exit 3' && sleep 4",
            "sub.sh",
            "sleep 2\n:\n",
        )
    };
    std::fs::write(rtq.home.join(script), text).unwrap();
    let id = rtq.ok(&["submit", "--shell", line]);
    rtq.run(&["wait", &id]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET /api/graph/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let graph: serde_json::Value =
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(graph["chain"], true, "{graph}");
    let boxes: Vec<_> = graph["programs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["script"] == 0)
        .collect();
    let states: Vec<_> = boxes.iter().map(|p| p["state"].as_str().unwrap()).collect();
    assert_eq!(
        states,
        ["done", "done", "done", "done", "skipped"],
        "{graph}"
    );
    // The one that is built into the shell has no time, the others do.
    let timed: Vec<_> = boxes.iter().map(|p| !p["ran_ms"].is_null()).collect();
    assert_eq!(timed, [true, false, true, true, false], "{graph}");
    let called = boxes[2]["calls"].as_u64().unwrap() as usize;
    let path = graph["nodes"][called]["path"].as_str().unwrap();
    assert!(path.ends_with(script), "{graph}");

    // The page reads the scripts of the boxes from here.
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "GET /api/chain/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let chain: serde_json::Value =
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    let lines: Vec<&str> = chain["text"].as_str().unwrap().split('\n').collect();
    for command in boxes {
        let number = command["line"].as_u64().unwrap() as usize;
        assert_eq!(command["written"], lines[number - 1], "{chain}");
    }
    assert_eq!(chain["calls"][0]["path"], path, "{chain}");
    // The copy from when the task started, and said to be.
    assert_eq!(chain["calls"][0]["as_now"], false, "{chain}");
}

/// Processes that are over long before the next look at them all.
#[cfg(windows)]
#[test]
fn short_lived_processes_are_caught_as_they_start() {
    let rtq = Rtq::new("short");
    std::fs::write(
        rtq.home.join("many.cmd"),
        "@for /l %%i in (1,1,40) do @cmd /d /c exit 0\r\n@ping -n 3 127.0.0.1 >nul\r\n",
    )
    .unwrap();
    rtq.ok(&["run", "--shell", ".\\many.cmd"]);
    let text = std::fs::read_to_string(rtq.home.join("tasks/1/processes.json")).unwrap();
    let tree: serde_json::Value = serde_json::from_str(&text).unwrap();
    let caught = tree["processes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["command"].as_str().unwrap().contains("exit 0"))
        .count();
    // Not all 40, as Windows does not promise to report every one.
    assert!(caught >= 20, "{caught}: {tree}");
}

#[test]
fn a_helper_left_behind_is_marked_as_still_running() {
    let rtq = Rtq::new("helper");
    // Its output goes elsewhere, so that it does not hold the log open. It
    // ends by itself after some seconds.
    let line = if cfg!(windows) {
        format!(
            "start /b cmd /d /c \"{}\" >nul 2>&1 & {}",
            sleep_command(8),
            sleep_command(2)
        )
    } else {
        "sleep 8 >/dev/null 2>&1 & sleep 2".to_string()
    };
    rtq.ok(&["run", "--shell", &line]);
    let text = std::fs::read_to_string(rtq.home.join("tasks/1/processes.json")).unwrap();
    let tree: serde_json::Value = serde_json::from_str(&text).unwrap();
    let left = tree["processes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["left_running"] == true)
        .count();
    assert!(left >= 1, "{tree}");
}

#[test]
fn cancelling_while_stopped_does_not_start_the_queue() {
    let rtq = Rtq::new("offline");
    let first = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let second = rtq.ok(&["submit", "--shell", "echo second"]);
    rtq.until(&first, "running");
    rtq.ok(&["stop", "--force"]);
    assert_eq!(rtq.state(&first), "queued");
    rtq.ok(&["cancel", &second]);
    assert_eq!(rtq.state(&second), "cancelled");
    assert!(rtq.ok(&["list"]).contains("rtq is not running"));
}

#[test]
fn only_one_instance_runs_and_starting_again_says_where_it_is() {
    let rtq = Rtq::new("one-instance");
    let first = rtq.ok(&["start"]);
    let url = first.rsplit(' ').next().unwrap().to_string();

    // Starting again in any way gives the same address and ends.
    for args in [&["start"][..], &["daemon"]] {
        let again = rtq.ok(args);
        assert!(
            again.contains("already running") && again.ends_with(&url),
            "rtq {args:?}: {again}"
        );
    }

    // The quiet start that other commands use says nothing.
    assert_eq!(rtq.ok(&["daemon", "--background"]), "");
}

/// A command that runs until the file `go` is in the folder of the queue.
fn until_go() -> String {
    if cfg!(windows) {
        "for /l %i in (1,1,60) do @if not exist go ping -n 2 127.0.0.1 >nul".into()
    } else {
        "for i in $(seq 600); do [ -e go ] && break; sleep 0.1; done".into()
    }
}

/// Starts `rtq stop` and returns once the background process has taken it.
fn stopping(rtq: &Rtq, args: &[&str]) -> Child {
    let child = rtq
        .command(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !rtq
        .ok(&["list"])
        .contains("once the running task has ended")
    {
        assert!(started.elapsed() < Duration::from_secs(20), "no stop");
        std::thread::sleep(Duration::from_millis(100));
    }
    child
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn stop_lets_the_running_task_finish_and_keeps_the_queue() {
    let rtq = Rtq::new("stop-waits");
    let running = rtq.ok(&["submit", "--shell", &until_go()]);
    rtq.until(&running, "running");
    let after = rtq.ok(&["submit", "--after", &running, "--shell", "echo after"]);
    let other = rtq.ok(&["submit", "--shell", "echo other"]);

    let stop = stopping(&rtq, &["stop"]);
    assert_eq!(rtq.state(&running), "running");
    std::fs::write(rtq.home.join("go"), "").unwrap();
    let stopped = stop.wait_with_output().unwrap();
    assert!(stopped.status.success(), "{}", said(&stopped));
    assert!(
        said(&stopped).contains("rtq stop --force"),
        "{}",
        said(&stopped)
    );

    assert!(rtq.ok(&["list"]).contains("rtq is not running"));
    assert_eq!(rtq.state(&running), "succeeded");
    assert_eq!([rtq.state(&after), rtq.state(&other)], ["queued"; 2]);
    rtq.ok(&["start"]);
    rtq.ok(&["wait", &after, &other]);
}

#[test]
fn a_stop_that_waits_can_be_taken_back() {
    let rtq = Rtq::new("stop-back");
    let running = rtq.ok(&["submit", "--shell", &until_go()]);
    rtq.until(&running, "running");
    let later = rtq.ok(&["submit", "--shell", "echo later"]);

    let stop = stopping(&rtq, &["stop"]);
    assert!(rtq.ok(&["start"]).contains("taken back"));
    let ended = stop.wait_with_output().unwrap();
    assert_eq!(ended.status.code(), Some(121), "{}", said(&ended));
    std::fs::write(rtq.home.join("go"), "").unwrap();
    rtq.ok(&["wait", &later]);
}

#[test]
fn a_forced_stop_runs_the_killed_task_first_with_the_same_variables() {
    let rtq = Rtq::new("stop-force");
    let print = if cfg!(windows) {
        "echo %WORD%"
    } else {
        "echo $WORD"
    };
    let line = format!("{print} && {}", until_go());
    let running = rtq.ok(&[
        "submit",
        "--priority",
        "low",
        "--env",
        "WORD=kept",
        "--shell",
        &line,
    ]);
    rtq.until(&running, "running");
    let after = rtq.ok(&["submit", "--after", &running, "--shell", "echo after"]);
    let other = rtq.ok(&["submit", "--shell", "echo other"]);

    // It also ends a stop that is waiting.
    let waiting = stopping(&rtq, &["stop"]);
    rtq.ok(&["stop", "--force"]);
    assert!(waiting.wait_with_output().unwrap().status.success());
    for id in [&running, &after, &other] {
        assert_eq!(rtq.state(id), "queued");
    }
    let listed = rtq.ok(&["list"]);
    let first = listed.lines().find(|line| line.starts_with('#')).unwrap();
    assert!(first.starts_with(&format!("#{running} ")), "{listed}");

    std::fs::write(rtq.home.join("go"), "").unwrap();
    rtq.ok(&["start"]);
    rtq.ok(&["wait", &after, &other]);
    assert!(rtq.ok(&["logs", &running]).contains("kept"));
    let started = |id: &str| {
        let json = rtq.ok(&["status", id, "--json"]);
        let task: serde_json::Value = serde_json::from_str(&json).unwrap();
        task["started_ms"].as_u64().unwrap()
    };
    assert!(started(&running) <= started(&other));
}

#[test]
fn clear_removes_what_waits_only_after_a_yes() {
    let rtq = Rtq::new("stop-clear");
    let running = rtq.ok(&["submit", "--shell", &until_go()]);
    rtq.until(&running, "running");
    let later = rtq.ok(&["submit", "--shell", "echo later"]);

    let refused = rtq.run(&["stop", "--clear"]);
    assert_eq!(refused.status.code(), Some(121), "{}", said(&refused));
    assert!(
        said(&refused).contains("1 task is waiting"),
        "{}",
        said(&refused)
    );
    assert!(
        said(&refused).contains("rtq stop --clear --yes"),
        "{}",
        said(&refused)
    );
    assert_eq!(rtq.state(&later), "queued");
    assert!(
        !rtq.ok(&["list"])
            .contains("once the running task has ended")
    );

    let stop = stopping(&rtq, &["stop", "--clear", "--yes"]);
    assert_eq!(rtq.state(&later), "cancelled");
    assert_eq!(rtq.state(&running), "running");
    std::fs::write(rtq.home.join("go"), "").unwrap();
    assert!(stop.wait_with_output().unwrap().status.success());
    assert_eq!(rtq.state(&running), "succeeded");
    rtq.ok(&["start"]);
    assert!(rtq.ok(&["list"]).contains("Nothing is running or waiting."));
}

#[test]
fn force_and_clear_leave_nothing_and_do_not_ask() {
    let rtq = Rtq::new("stop-all");
    let running = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&running, "running");
    let later = rtq.ok(&["submit", "--shell", "echo later"]);

    rtq.ok(&["stop", "--force", "--clear"]);
    assert_eq!([rtq.state(&running), rtq.state(&later)], ["cancelled"; 2]);

    // Also while rtq is not running, after a yes.
    rtq.ok(&["start"]);
    let running = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&running, "running");
    rtq.ok(&["stop", "--force"]);
    assert_eq!(rtq.run(&["stop", "--clear"]).status.code(), Some(121));
    assert_eq!(rtq.state(&running), "queued");
    assert!(
        rtq.ok(&["stop", "--clear", "--yes"])
            .contains("not running")
    );
    assert_eq!(rtq.state(&running), "cancelled");
}

#[test]
fn a_limit_deletes_the_oldest_tasks_only_after_a_yes() {
    let rtq = Rtq::new("limits");
    for word in ["one", "two", "three"] {
        rtq.ok(&["run", "--shell", &format!("echo {word}")]);
    }

    // Room for the newest task and a little more, but not for two.
    let newest: u64 = std::fs::read_dir(rtq.home.join("tasks/3"))
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();
    let limit = ((newest + 100) as f64 / f64::from(1u32 << 30)).to_string();
    let refused = rtq.run(&["config", "set", "keep_logs_gb", &limit]);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(121), "{said}");
    assert!(said.contains("2 finished tasks"), "{said}");
    assert!(said.contains("--yes"), "{said}");
    assert!(rtq.ok(&["config"]).contains("keep_logs_gb = 0\n"));

    rtq.ok(&["config", "set", "keep_logs_gb", &limit, "--yes"]);
    let started = Instant::now();
    while rtq.run(&["status", "2"]).status.code() != Some(127) {
        assert!(started.elapsed() < Duration::from_secs(30), "not deleted");
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(!rtq.home.join("tasks/1").exists());
    assert_eq!(rtq.state("3"), "succeeded");
    // Deleting logs keeps the run times.
    let history = std::fs::read_to_string(rtq.home.join("history.jsonl")).unwrap();
    assert_eq!(history.lines().count(), 3);

    // Ids are not reused, also after a restart.
    rtq.ok(&["stop", "--yes"]);
    assert_eq!(rtq.ok(&["submit", "--shell", "echo four"]), "4");
}

#[test]
fn the_page_can_restart_and_stop_rtq() {
    let rtq = Rtq::new("control");
    // A fixed port, so the page stays at the same address over a restart.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    rtq.ok(&["config", "set", "web_port", &port.to_string()]);
    let running = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&running, "running");
    let later = rtq.ok(&["submit", "--shell", "echo later"]);
    let address = format!("127.0.0.1:{port}");
    let send = |request: String| {
        let mut stream = TcpStream::connect(&address).ok()?;
        stream.write_all(request.as_bytes()).ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        Some(answer)
    };
    let post = |origin: &str, body: &str| {
        send(format!(
            "POST /api/control HTTP/1.1\r\nHost: {address}\r\nOrigin: {origin}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        ))
        .unwrap()
    };
    let pid = || {
        let answer = send(format!(
            "GET /api/instance HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        ))?;
        answer
            .split_once("\"pid\":")
            .map(|(_, rest)| rest.to_string())
    };
    let own = format!("http://{address}");

    let stop = r#"{"action":"stop"}"#;
    assert!(post("http://attacker.example", stop).starts_with("HTTP/1.1 403"));
    assert_eq!(rtq.state(&running), "running");

    // A browser keeps a connection open between requests. It has to end with
    // the process that accepted it, or the page waits on it for good.
    let mut kept = TcpStream::connect(&address).unwrap();
    kept.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let ask = format!("GET /api/instance HTTP/1.1\r\nHost: {address}\r\n\r\n");
    kept.write_all(ask.as_bytes()).unwrap();
    assert!(kept.read(&mut [0; 1024]).unwrap() > 0);

    let first = pid().unwrap();
    let restarted = post(&own, r#"{"action":"restart"}"#);
    assert!(restarted.starts_with("HTTP/1.1 200"), "{restarted}");
    // It waits for the running task.
    assert!(rtq.ok(&["list"]).contains("rtq restarts once"));
    assert_eq!(pid().unwrap(), first);
    rtq.ok(&["cancel", &running]);
    let started = Instant::now();
    while pid().is_none_or(|now| now == first) {
        assert!(started.elapsed() < Duration::from_secs(20), "no restart");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(rtq.state(&running), "cancelled");
    let mut rest = Vec::new();
    if let Err(e) = kept.read_to_end(&mut rest) {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        assert!(!matches!(e.kind(), TimedOut | WouldBlock), "still open");
    }
    // What waited runs in the new process.
    rtq.ok(&["wait", &later]);

    // With nothing running, it stops at once.
    let stopped = post(&own, r#"{"action":"stop"}"#);
    assert!(stopped.starts_with("HTTP/1.1 200"), "{stopped}");
    let started = Instant::now();
    while !rtq.ok(&["list"]).contains("rtq is not running") {
        assert!(started.elapsed() < Duration::from_secs(20), "no stop");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_task_keeps_the_rtq_command_that_added_it() {
    let rtq = Rtq::new("typed");
    rtq.ok(&["run", "--name", "say hello", "--shell", "echo hello"]);
    let json: serde_json::Value =
        serde_json::from_str(&rtq.ok(&["status", "1", "--json"])).unwrap();
    assert_eq!(json["command"], "echo hello");
    assert_eq!(
        json["rtq_command"],
        r#"rtq run --name "say hello" --shell "echo hello""#
    );
}

#[test]
fn a_task_gets_the_given_variables_and_secrets_are_not_kept() {
    let rtq = Rtq::new("env");
    let echo = if cfg!(windows) {
        "echo %PLAIN% %MY_TOKEN% %HUSH%"
    } else {
        "echo $PLAIN $MY_TOKEN $HUSH"
    };
    let output = rtq.ok(&[
        "run",
        "--env",
        "PLAIN=seen-value",
        "--env",
        "MY_TOKEN=first-hidden",
        "--secret-env=HUSH=second-hidden",
        "--shell",
        echo,
    ]);
    // The command has the real values.
    assert!(
        output.contains("seen-value first-hidden second-hidden"),
        "{output}"
    );

    let status = rtq.ok(&["status", "1", "--json"]);
    let saved = std::fs::read_to_string(rtq.home.join("tasks/1/task.json")).unwrap();
    let history = std::fs::read_to_string(rtq.home.join("history.jsonl")).unwrap();
    for text in [&status, &saved, &history] {
        assert!(!text.contains("first-hidden"), "{text}");
        assert!(!text.contains("second-hidden"), "{text}");
    }
    assert!(status.contains("MY_TOKEN=****"), "{status}");
    assert!(status.contains("PLAIN=seen-value"), "{status}");

    // A mistake does not repeat what may be a secret.
    let refused = rtq.run(&["submit", "--secret-env", "no-name-here", "--shell", "echo"]);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(121), "{said}");
    assert!(said.contains("--secret-env needs NAME=VALUE"), "{said}");
    assert!(!said.contains("no-name-here"), "{said}");
}

#[test]
fn given_variables_win_over_inherited_ones_and_find_the_program() {
    let rtq = Rtq::new("env-path");
    let tools = rtq.home.join("tools");
    std::fs::create_dir(&tools).unwrap();
    // A link on Linux, as running a file that was just written can fail.
    #[cfg(windows)]
    std::fs::write(tools.join("rtq-tool.cmd"), "@echo found %RTQ_NO_TRAY%\r\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/bin/sh", tools.join("rtq-tool")).unwrap();

    let path = format!("PATH={}", tools.display());
    // Every command here inherits RTQ_NO_TRAY=1.
    let mut args = vec![
        "run",
        "--env",
        &path,
        "--env",
        "RTQ_NO_TRAY=given",
        "--",
        "rtq-tool",
    ];
    if cfg!(unix) {
        args.extend(["-c", "echo found $RTQ_NO_TRAY"]);
    }
    let out = rtq.ok(&args);
    assert!(out.contains("found given"), "{out}");
}

#[test]
fn the_view_of_one_task_has_its_environment_without_secrets() {
    let rtq = Rtq::new("env-view");
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |path: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let id = rtq.ok(&[
        "submit",
        "--env",
        "PLAIN=seen-value",
        "--secret-env",
        "HUSH=hidden-value",
        "--shell",
        &sleep_command(30),
    ]);
    rtq.until(&id, "running");

    let task = get("/api/task/1");
    // Inherited by every command here.
    assert!(task.contains(r#"["RTQ_NO_TRAY","1"]"#), "{task}");
    assert!(task.contains(r#"["PLAIN","seen-value"]"#), "{task}");
    assert!(task.contains(r#"["HUSH","****"]"#), "{task}");
    assert!(!task.contains("hidden-value"), "{task}");
    // The lists are asked for often, so they leave the environment out.
    assert!(!get("/api/queue").contains("RTQ_NO_TRAY"));

    rtq.ok(&["cancel", &id]);
    rtq.until(&id, "cancelled");
    let task = get("/api/task/1");
    assert!(task.contains(r#"["RTQ_NO_TRAY",null]"#), "{task}");
    assert!(task.contains(r#"["PLAIN","seen-value"]"#), "{task}");
    assert!(!task.contains("hidden-value"), "{task}");
}

#[test]
fn a_task_gets_the_variables_of_one_env_file() {
    let rtq = Rtq::new("env-file");
    let project = rtq.home.join("project");
    let deep = project.join("src");
    std::fs::create_dir_all(&deep).unwrap();
    let write = |path: &std::path::Path, text: &str| std::fs::write(path, text).unwrap();
    // Not looked for.
    write(&deep.join(".env"), "FROM=plain\n");
    write(&rtq.home.join("set.env"), "FROM=setting\n");
    write(&rtq.home.join("given.env"), "FROM=given\n");
    let echo = if cfg!(windows) {
        "echo [%FROM%] [%MY_TOKEN%] [%RTQ_NO_TRAY%]"
    } else {
        "echo [$FROM] [$MY_TOKEN] [$RTQ_NO_TRAY]"
    };
    let cwd = deep.display().to_string();
    let run = |more: &[&str]| {
        let mut args = vec!["run", "--cwd", &cwd, "--shell", echo];
        args.extend(more);
        rtq.ok(&args)
    };

    let set = rtq.home.join("set.env").display().to_string();
    rtq.ok(&["config", "set", "env_file", &set]);
    assert!(run(&[]).contains("[setting]"));

    write(
        &project.join(".rtq.env"),
        "FROM=found\nMY_TOKEN=file-hidden\nRTQ_NO_TRAY=from-file\n",
    );
    // The file wins over what is inherited, and the command has the real values.
    let out = run(&[]);
    assert!(out.contains("[found] [file-hidden] [from-file]"), "{out}");
    // `--env` wins over the file.
    let out = run(&["--env", "FROM=typed"]);
    assert!(out.contains("[typed] [file-hidden]"), "{out}");
    // A given path is relative to the caller, not to the task's folder.
    let out = run(&["--env-file", "given.env"]);
    assert!(out.contains("[given]"), "{out}");

    let status = rtq.ok(&["status", "2", "--json"]);
    let saved = std::fs::read_to_string(rtq.home.join("tasks/2/task.json")).unwrap();
    for text in [&status, &saved] {
        assert!(!text.contains("file-hidden"), "{text}");
    }
    assert!(
        status.contains("MY_TOKEN=****") || status.contains(r#""MY_TOKEN": "****""#),
        "{status}"
    );

    // A chosen file that cannot be used stops the task from being added.
    let refused = |args: &[&str], says: &str| {
        let out = rtq.run(args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(121), "{said}");
        assert!(said.contains(says), "{said}");
        assert!(!said.contains("bad-hidden"), "{said}");
    };
    refused(
        &["submit", "--env-file", "missing.env", "--shell", "echo"],
        "cannot read",
    );
    write(&project.join(".rtq.env"), "bad-hidden\n");
    refused(
        &["submit", "--cwd", &cwd, "--shell", "echo"],
        "line 1 is not NAME=VALUE",
    );
    assert_eq!(rtq.run(&["status", "5"]).status.code(), Some(127));
}

#[test]
fn an_env_file_adds_folders_to_path() {
    let rtq = Rtq::new("env-prepend");
    let project = rtq.home.join("project");
    let deep = project.join("src");
    let tools = project.join("tools");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(&tools).unwrap();
    // A program that only the added folder has.
    let program = tools.join(if cfg!(windows) {
        "rtq-own-tool.cmd"
    } else {
        "rtq-own-tool"
    });
    let text = if cfg!(windows) {
        "@echo own-tool-ran\r\n"
    } else {
        "#!/bin/sh\necho own-tool-ran\n"
    };
    write_env(&program, text);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_env(&project.join(".rtq.env"), "prepend PATH=tools\n");
    let cwd = deep.display().to_string();

    // Both the program that is named and one in a shell line are found.
    let out = rtq.ok(&["run", "--cwd", &cwd, "--", "rtq-own-tool"]);
    assert!(out.contains("own-tool-ran"), "{out}");
    // The inherited `PATH` is still there: `git` is found on it.
    let out = rtq.ok(&[
        "run",
        "--cwd",
        &cwd,
        "--shell",
        "rtq-own-tool && git --version",
    ]);
    assert!(out.contains("own-tool-ran"), "{out}");
    assert!(out.contains("git version"), "{out}");

    // Only the folder is kept once the task has ended, and it is added again.
    let status = rtq.ok(&["status", "2", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&status).unwrap();
    assert_eq!(status["prepended"][0][1], tools.display().to_string());
    assert_eq!(status["set_env"], serde_json::json!({}));
    let copy = std::fs::read_to_string(rtq.home.join("tasks/2/env_file.json")).unwrap();
    assert!(copy.contains("prepend PATH=tools"), "{copy}");
    std::fs::remove_file(project.join(".rtq.env")).unwrap();
    let again = rtq.ok(&["resubmit", "2"]);
    let out = rtq.ok(&["wait", &again]);
    assert!(out.contains("own-tool-ran"), "{out}");
}

#[test]
fn tasks_that_wait_for_each_other_run_in_that_order() {
    let rtq = Rtq::new("after");
    // Shortest first would run the later steps first.
    std::fs::write(rtq.home.join("config.toml"), "web_port = 0\n").unwrap();
    let step = |name: &str, estimate: &str, after: Option<&str>| {
        let line = format!("echo {name}>> out.txt");
        let mut args = vec!["submit", "--estimate", estimate, "--shell", &line];
        if let Some(id) = after {
            args.extend(["--after", id]);
        }
        rtq.ok(&args)
    };
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&blocker, "running");
    let configure = step("configure", "10m", None);
    let build = step("build", "5m", Some(&configure));
    let test = step("test", "1s", Some(&build));
    let status = rtq.ok(&["status", &test]);
    assert!(status.contains(&format!("after task {build}")), "{status}");
    rtq.ok(&["cancel", &blocker]);
    rtq.ok(&["wait", &test]);
    let written = || std::fs::read_to_string(rtq.home.join("out.txt")).unwrap();
    let steps = || written().split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(steps(), "configure build test");
    // Finished tasks still say which belong together.
    let list = rtq.ok(&["list"]);
    for id in [&configure, &build] {
        assert!(list.contains(&format!("waited for task {id}  [")), "{list}");
    }

    // One step brings the whole chain along, and says which became which.
    std::fs::remove_file(rtq.home.join("out.txt")).unwrap();
    let out = rtq.run(&["resubmit", &build]);
    let said = String::from_utf8_lossy(&out.stderr);
    let new = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(said.contains("task 2 as 5, 3 as 6, 4 as 7"), "{said}");
    assert_eq!(new, "6");
    rtq.ok(&["wait", "7"]);
    assert_eq!(steps(), "configure build test");

    let refused = rtq.run(&["resubmit", &build, "--after", &blocker]);
    assert_eq!(refused.status.code(), Some(121));
}

#[test]
fn a_step_that_does_not_succeed_keeps_the_later_ones_from_running() {
    let rtq = Rtq::new("after-failed");
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&blocker, "running");
    let first = rtq.ok(&["submit", "--shell", "exit 1"]);
    let second = rtq.ok(&["submit", "--after", &first, "--shell", "echo no"]);
    let third = rtq.ok(&["submit", "--after", &second, "--shell", "echo no"]);
    rtq.ok(&["cancel", &blocker]);
    let out = rtq.run(&["wait", &third]);
    assert_eq!(out.status.code(), Some(125));
    let said = String::from_utf8_lossy(&out.stderr);
    let why = format!("task {second}, which it waited for, did not run");
    assert!(said.contains(&why), "{said}");
    let status = rtq.ok(&["status", &second]);
    assert!(status.contains("which it waited for, failed"), "{status}");

    // Also one that is added when it has failed already.
    let late = rtq.ok(&["submit", "--after", &first, "--shell", "echo no"]);
    assert_eq!(rtq.state(&late), "cancelled");

    let none = rtq.run(&["submit", "--after", "99", "--shell", "echo no"]);
    assert_eq!(none.status.code(), Some(121));

    // Cancelling a step takes the later ones along, and says so.
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let next = rtq.ok(&["submit", "--after", &blocker, "--shell", "echo no"]);
    rtq.until(&blocker, "running");
    rtq.ok(&["cancel", &blocker]);
    rtq.until(&next, "cancelled");

    // Stopping rtq does not, even at once: the running one is run again.
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    let next = rtq.ok(&["submit", "--after", &blocker, "--shell", "echo no"]);
    rtq.until(&blocker, "running");
    rtq.ok(&["stop", "--force"]);
    assert_eq!(rtq.state(&next), "queued");
}

fn write_env(path: &std::path::Path, text: &str) {
    std::fs::write(path, text).unwrap();
}

#[test]
fn resubmit_cancels_the_task_and_keeps_what_was_not_changed() {
    let rtq = Rtq::new("resubmit");
    let folder = rtq.home.join("work");
    std::fs::create_dir_all(&folder).unwrap();
    let print = if cfg!(windows) {
        "echo %GREETING% %API_TOKEN%> out.txt"
    } else {
        "echo $GREETING $API_TOKEN > out.txt"
    };
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&blocker, "running");
    let first = rtq.ok(&[
        "submit",
        "--name",
        "greet",
        "--estimate",
        "4m",
        "--cwd",
        folder.to_str().unwrap(),
        "--env",
        "GREETING=hello",
        "--env",
        "API_TOKEN=sesame",
        "--shell",
        print,
    ]);
    let status = |id: &str| -> serde_json::Value {
        serde_json::from_str(&rtq.ok(&["status", id, "--json"])).unwrap()
    };

    // A mistake leaves the old task as it was.
    let bad = rtq.run(&["resubmit", &first, "--cwd", "no-such-folder"]);
    assert_eq!(bad.status.code(), Some(121));
    assert_eq!(rtq.state(&first), "queued");

    // A waiting task, whose hidden value is still there.
    let second = rtq.ok(&["resubmit", &first, "--estimate", "5m"]);
    assert_eq!(rtq.state(&first), "cancelled");
    let new = status(&second);
    assert_eq!(new["title"], "greet");
    assert_eq!(new["expected_secs"], 300);
    assert_eq!(new["cwd"], status(&first)["cwd"]);
    assert_eq!(new["set_env"]["API_TOKEN"], "****");
    assert_eq!(new["resubmit_of"], first.parse::<u64>().unwrap());
    assert_eq!(status(&first)["resubmit_of"], serde_json::Value::Null);

    // A running task.
    let third = rtq.ok(&["resubmit", &blocker, "--shell", "echo short"]);
    rtq.until(&blocker, "cancelled");
    rtq.ok(&["wait", &second]);
    rtq.ok(&["wait", &third]);
    let written = || std::fs::read_to_string(folder.join("out.txt")).unwrap();
    assert_eq!(written().trim(), "hello sesame");

    // A finished task no longer has the hidden value.
    let refused = rtq.run(&["resubmit", &second]);
    assert_eq!(refused.status.code(), Some(121));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("API_TOKEN"));
    let fourth = rtq.ok(&["resubmit", &second, "--secret-env", "API_TOKEN=again"]);
    rtq.ok(&["wait", &fourth]);
    assert_eq!(written().trim(), "hello again");

    // An env file that was not named is not read again, so the old `--env` stays.
    write_env(&folder.join(".rtq.env"), "GREETING=found");
    let fifth = rtq.ok(&["resubmit", &second, "--secret-env", "API_TOKEN=x"]);
    rtq.ok(&["wait", &fifth]);
    assert_eq!(written().trim(), "hello x");

    // A named one is added, and can give a hidden value again.
    let file = rtq.home.join("new.env");
    write_env(&file, "GREETING=bye\nAPI_TOKEN=from-file");
    let file = file.display().to_string();
    let sixth = rtq.ok(&["resubmit", &second, "--env-file", &file]);
    rtq.ok(&["wait", &sixth]);
    assert_eq!(written().trim(), "bye from-file");

    assert_eq!(rtq.run(&["resubmit", "99"]).status.code(), Some(127));
}

#[test]
fn the_page_links_resubmitted_tasks_both_ways() {
    let rtq = Rtq::new("resubmit-links");
    rtq.ok(&["run", "--shell", "echo one"]);
    for _ in 0..2 {
        let again = rtq.ok(&["resubmit", "1"]);
        rtq.ok(&["wait", &again]);
    }
    let links = |id: u64| -> serde_json::Value {
        let url = rtq.ok(&["web", "--print"]);
        let address = url.trim_start_matches("http://").trim_end_matches('/');
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/resubmits/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let expected = serde_json::json!({ "of": null, "of_kept": false, "later": [2, 3] });
    assert_eq!(links(1), expected);
    let expected = serde_json::json!({ "of": 1, "of_kept": true, "later": [] });
    assert_eq!(links(3), expected);

    // As when `keep_logs_gb` has removed the old task: the number stays.
    rtq.ok(&["stop"]);
    std::fs::remove_dir_all(rtq.home.join("tasks/1")).unwrap();
    let expected = serde_json::json!({ "of": 1, "of_kept": false, "later": [] });
    assert_eq!(links(3), expected);
}

#[test]
fn a_refused_command_is_only_added_with_force() {
    let rtq = Rtq::new("deny");
    std::fs::write(
        rtq.home.join("refused"),
        "# too slow\necho (all|everything)\n",
    )
    .unwrap();
    let submit = [
        "submit",
        "--deny-file",
        "refused",
        "--shell",
        "echo everything",
    ];
    let out = rtq.run(&submit);
    assert_eq!(out.status.code(), Some(121));
    let error = String::from_utf8_lossy(&out.stderr);
    for part in ["echo (all|everything)", "refused", "--force"] {
        assert!(error.contains(part), "{error}");
    }
    // Nothing was added, so the first task that gets in is task 1.
    let mut forced = submit.to_vec();
    forced.insert(1, "--force");
    assert_eq!(rtq.ok(&forced), "1");
    let out = rtq.run(&[
        "run",
        "--deny-file",
        "no-such-file",
        "--force",
        "--shell",
        "echo",
    ]);
    assert_eq!(out.status.code(), Some(121));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot read"));
}

#[test]
fn a_refusal_file_knows_letters_of_other_alphabets() {
    let rtq = Rtq::new("deny-letters");
    let file = rtq.home.join(".rtq-deny");
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(16)
    };
    TestRunner::new(config)
        .run(&"[a-zåäöéλж]{1,8}", |word| {
            // Case is ignored for these letters too, they are part of a `\w+`,
            // and `\b` sees no edge between one of them and an English letter.
            let text = format!("^echo (?i){word}$\n^true \\w+$\nrm\\b\n");
            std::fs::write(&file, text).unwrap();
            let refused = [
                (format!("echo {}", word.to_uppercase()), "(?i)"),
                (format!("true {word}"), "\\w+"),
            ];
            for (command, pattern) in refused {
                let out = rtq.run(&["submit", "--shell", &command]);
                let error = String::from_utf8_lossy(&out.stderr);
                prop_assert_eq!(out.status.code(), Some(121), "{}", error);
                prop_assert!(error.contains(pattern), "{}", error);
            }
            // An added task shows that the last pattern did not match.
            rtq.ok(&["submit", "--shell", &format!("echo rmö{word}")]);
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_refusal_file_comes_from_the_folder_and_else_from_the_settings() {
    let rtq = Rtq::new("deny-lookup");
    let set = rtq.home.join("set");
    std::fs::write(&set, "from-settings").unwrap();
    rtq.ok(&["config", "set", "deny_file", set.to_str().unwrap()]);
    let refused = |args: &[&str]| {
        let out = rtq.run(args);
        assert_eq!(out.status.code(), Some(121));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let error = refused(&["submit", "--shell", "echo from-settings"]);
    assert!(error.contains("`from-settings`"), "{error}");

    // A file at the task's folder or above takes the place of the setting's.
    let deep = rtq.home.join("project").join("deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(rtq.home.join("project").join(".rtq-deny"), "from-folder").unwrap();
    let cwd = deep.to_str().unwrap();
    let error = refused(&["submit", "--cwd", cwd, "--shell", "echo from-folder"]);
    assert!(error.contains(".rtq-deny"), "{error}");
    let other = ["submit", "--cwd", cwd, "--shell", "echo from-settings"];
    assert_eq!(rtq.ok(&other), "1");
}

#[test]
fn the_refusal_file_of_a_task_is_kept_as_it_was_when_it_was_added() {
    let rtq = Rtq::new("deny-view");
    let file = rtq.home.join(".rtq-deny");
    let plain = rtq.ok(&["submit", "--shell", "echo before"]);
    std::fs::write(&file, "# why it is refused\nslow\n").unwrap();
    let allowed = rtq.ok(&["submit", "--shell", "echo quick"]);
    let forced = rtq.ok(&["submit", "--force", "--shell", "echo slow"]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |path: String| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer.split_once("\r\n\r\n").unwrap().1.to_string()
    };
    std::fs::remove_file(&file).unwrap();
    let refusal = |id: &str| -> serde_json::Value {
        serde_json::from_str(&get(format!("/api/refusal/{id}"))).unwrap()
    };

    assert!(refusal(&plain).is_null());
    let kept = refusal(&allowed);
    assert_eq!(kept["text"], "# why it is refused\nslow\n");
    assert!(kept["path"].as_str().unwrap().ends_with(".rtq-deny"));
    assert_eq!(kept["forced"], false);
    assert!(kept["matched"].is_null());
    assert_eq!(refusal(&forced)["forced"], true);
    assert_eq!(refusal(&forced)["matched"], 2);
    // Only the route for the copy has it.
    for path in [format!("/api/task/{allowed}"), "/api/queue".into()] {
        assert!(!get(path).contains("why it is refused"));
    }
    let task = rtq.home.join("tasks").join(&allowed).join("task.json");
    assert!(
        !std::fs::read_to_string(task)
            .unwrap()
            .contains("why it is refused")
    );
}

#[test]
fn a_task_that_is_added_again_is_checked_again() {
    let rtq = Rtq::new("deny-resubmit");
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&blocker, "running");
    std::fs::write(rtq.home.join(".rtq-deny"), "slow").unwrap();
    let first = rtq.ok(&["submit", "--force", "--shell", "echo slow"]);

    // A refusal leaves the old task where it was.
    let out = rtq.run(&["resubmit", &first]);
    assert_eq!(out.status.code(), Some(121));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--force"));
    assert_eq!(rtq.state(&first), "queued");

    rtq.ok(&["resubmit", &first, "--force"]);
    assert_eq!(rtq.state(&first), "cancelled");
}

fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    writer.into()
}

#[test]
fn a_reader_that_closes_early_ends_every_command_quietly() {
    let rtq = Rtq::new("closed-pipe");
    let done = rtq.ok(&["submit", "--shell", "echo output"]);
    rtq.ok(&["wait", &done]);

    for args in [
        &["list"][..],
        &["list", "--json"],
        &["status", &done],
        &["status", &done, "--json"],
        &["logs", &done],
        &["logs", &done, "--tail", "1"],
        &["config"],
        &["web", "--print"],
        &["start"],
        &["submit", "--shell", "echo more"],
    ] {
        let out = rtq.unread(args);
        assert_eq!(out.status.code(), Some(0), "rtq {args:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.is_empty(), "rtq {args:?}: {said}");
    }

    // The progress lines still arrive on standard error, and the finished task's
    // exit code is passed on.
    let out = rtq.unread(&["run", "--shell", "echo hello && exit 3"]);
    assert_eq!(out.status.code(), Some(3));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("panicked"), "{said}");
}

#[test]
fn a_closed_pipe_neither_stops_a_task_nor_leaves_a_cancel_half_done() {
    let rtq = Rtq::new("closed-pipe-task");
    let command = format!("echo started && {}", sleep_command(30));

    // Both streams closed, as with `2>&1 | head`: the wait ends, the task goes on.
    let status = rtq
        .command(&["run", "--shell", &command])
        .stdout(closed_pipe())
        .stderr(closed_pipe())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(124));
    rtq.until("1", "running");

    // Only the output of the task finds the pipe closed here.
    let out = rtq.unread(&["wait", "1", "--follow"]);
    assert_eq!(out.status.code(), Some(124));
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("panicked"), "{said}");
    assert_eq!(rtq.state("1"), "running");

    let waiting = rtq.ok(&["submit", "--shell", "echo waiting"]);
    assert_eq!(
        rtq.unread(&["cancel", &waiting, "1"]).status.code(),
        Some(0)
    );
    assert_eq!(rtq.state(&waiting), "cancelled");
    rtq.until("1", "cancelled");
}

/// A running `rtq events`, ended when dropped so that its folder can go.
struct Listening {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Listening {
    /// Started while rtq is not running, so that it hears how rtq starts.
    fn new(rtq: &Rtq) -> Listening {
        let mut child = rtq
            .command(&["events"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = BufReader::new(child.stderr.take().unwrap());
        let mut first = String::new();
        said.read_line(&mut first).unwrap();
        assert!(first.contains("waiting for it"), "{first}");
        let out = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = send.send(line);
            }
        });
        Listening { child, lines }
    }

    /// The next event, as its name and, for a task, its id and state.
    fn next(&self) -> String {
        let line = self.lines.recv_timeout(Duration::from_secs(20)).unwrap();
        let json: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(json["at_ms"].as_u64().is_some(), "{line}");
        let mut event = json["event"].as_str().unwrap().to_string();
        if let Some(id) = json["id"].as_u64() {
            event += &format!(" {id}");
        }
        if let Some(state) = json["state"].as_str() {
            event += &format!(" {state}");
        }
        event
    }

    fn expect(&self, events: &[&str]) {
        for event in events {
            assert_eq!(self.next(), *event);
        }
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn events_tell_what_happens_to_tasks() {
    let rtq = Rtq::new("events");
    let listening = Listening::new(&rtq);
    // Listening starts nothing.
    std::thread::sleep(Duration::from_secs(1));
    assert!(rtq.ok(&["list"]).contains("rtq is not running"));

    let running = rtq.ok(&["submit", "--estimate", "1s", "--shell", &sleep_command(30)]);
    listening.expect(&["rtq_started", "added 1 queued", "started 1 running"]);
    listening.expect(&["late 1 running"]);
    let waiting = rtq.ok(&["submit", "--shell", "exit 3"]);
    listening.expect(&["added 2 queued"]);
    let dropped = rtq.ok(&["submit", "--shell", "echo never"]);
    rtq.ok(&["cancel", &dropped]);
    listening.expect(&["added 3 queued", "cancelled 3 cancelled"]);
    rtq.ok(&["config", "set", "aging", "2"]);
    listening.expect(&["settings_changed"]);

    rtq.ok(&["cancel", &running]);
    listening.expect(&["cancelled 1 cancelled", "started 2 running"]);
    listening.expect(&["finished 2 failed", "queue_empty"]);
    assert_eq!(rtq.state(&waiting), "failed");

    rtq.run(&["run", "--", "no-such-program-rtq"]);
    listening.expect(&["added 4 queued", "started 4 running"]);
    listening.expect(&["finished 4 failed", "queue_empty"]);

    let cut_off = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&cut_off, "running");
    listening.expect(&["added 5 queued", "started 5 running"]);
    rtq.ok(&["stop", "--force"]);
    listening.expect(&["interrupted 5 queued", "rtq_stopping"]);

    // It goes on listening to the next one.
    rtq.ok(&["start"]);
    listening.expect(&["rtq_started", "started 5 running"]);
}

#[test]
fn the_web_page_is_sent_events() {
    let rtq = Rtq::new("web-events");
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let ask = |host: &str, more: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let request = format!("GET /api/events HTTP/1.1\r\nHost: {host}\r\n{more}\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        BufReader::new(stream)
    };
    let until = |stream: &mut BufReader<TcpStream>, wanted: &str| loop {
        let mut line = String::new();
        assert!(stream.read_line(&mut line).unwrap() > 0, "no {wanted}");
        if line.contains(wanted) {
            break;
        }
    };

    for (host, more) in [
        ("attacker.example", ""),
        (address, "Origin: http://attacker.example\r\n"),
    ] {
        until(&mut ask(host, more), "403");
    }

    let mut page = ask(address, "");
    until(&mut page, "text/event-stream");
    // Another stream, and other requests, are not held up by an open one.
    let mut second = ask(address, "");
    until(&mut second, "retry:");
    rtq.ok(&["submit", "--shell", "echo hi"]);
    until(&mut page, r#""event":"added""#);
    until(&mut second, r#""event":"finished""#);
}

/// Writes a script that can be run as it is, and returns its path.
fn script(rtq: &Rtq, name: &str, windows: &str, unix: &str) -> String {
    if cfg!(windows) {
        let path = rtq.home.join(format!("{name}.cmd"));
        std::fs::write(&path, format!("@echo off\r\n{windows}\r\n")).unwrap();
        return path.display().to_string();
    }
    let path = rtq.home.join(name);
    // Written by another process: one that this one forks meanwhile would hold
    // the file open, and then it cannot be run.
    let status = Command::new("sh")
        .args([
            "-c",
            "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$0\" && chmod +x \"$0\"",
        ])
        .arg(&path)
        .arg(unix)
        .status()
        .unwrap();
    assert!(status.success());
    path.display().to_string()
}

#[test]
fn a_new_script_is_estimated_from_the_scripts_and_programs_run_before() {
    let rtq = Rtq::new("sum");
    let file = |name: &str, text: &str| std::fs::write(rtq.home.join(name), text).unwrap();
    let wait = |secs: u32| {
        if cfg!(windows) {
            format!("@ping -n {} 127.0.0.1 >nul\n", secs + 1)
        } else {
            format!("sleep {secs}\n")
        }
    };
    let (shell, kind, call) = if cfg!(windows) {
        (["cmd", "/c"], "cmd", "@call .\\")
    } else {
        (["sh", "-e"], "sh", ". ./")
    };
    let part = format!("part.{kind}");
    file(&part, &wait(2));
    let run = |name: &str, text: String| {
        let job = format!("{name}.{kind}");
        file(&job, &text);
        // Without the folder, `cmd` may not look in the current one.
        let path = format!("./{job}").replace('/', std::path::MAIN_SEPARATOR_STR);
        let id = rtq.ok(&["submit", "--", shell[0], shell[1], &path]);
        rtq.ok(&["wait", &id]);
        let view: serde_json::Value =
            serde_json::from_str(&rtq.ok(&["status", &id, "--json"])).unwrap();
        view
    };
    let calls_part = format!("{call}{part}\n");
    let first = run("first", calls_part.clone());
    assert!(first["own_estimates"]["scripts_secs"].is_null(), "{first}");

    // Never run, but made of a script and a program that were.
    let second = run("second", format!("{calls_part}{}", wait(2)));
    assert_eq!(second["source"], "scripts", "{second}");
    let sum = second["own_estimates"]["scripts_secs"].as_u64().unwrap();
    assert!((2..=8).contains(&sum), "{second}");

    let third = run("third", format!("{calls_part}{}", wait(1)));
    assert!(third["own_estimates"]["scripts_secs"].is_null(), "{third}");
    let least = third["own_estimates"]["scripts_at_least_secs"].as_u64();
    assert!(least.unwrap() >= 1, "{third}");
}

#[test]
fn an_estimator_is_asked_when_the_task_is_added() {
    let rtq = Rtq::new("estimator");
    let status = |id: &str| -> serde_json::Value {
        serde_json::from_str(&rtq.ok(&["status", id, "--json"])).unwrap()
    };
    // Answers only when the shell has the task's command and environment.
    let line = if cfg!(windows) {
        "if \"%RTQ_TASK_COMMAND% %MARK%\"==\"echo here\" echo 90.2"
    } else {
        "[ \"$RTQ_TASK_COMMAND $MARK\" = \"echo here\" ] && echo 90.2"
    };
    let add = |more: &[&str]| {
        let mut args = vec!["submit", "--env", "MARK=here"];
        args.extend(more);
        args.extend(["--shell", "echo"]);
        rtq.ok(&args)
    };

    // History would say a few seconds at most, and comes after the estimator.
    let first = add(&[]);
    rtq.ok(&["wait", &first]);
    let second = add(&["--estimator-shell", line]);
    rtq.ok(&["wait", &second]);
    let view = status(&second);
    assert_eq!(view["expected_secs"], 91);
    assert_eq!(view["source"], "estimator");
    assert_eq!(view["own_estimates"]["estimator_secs"], 91);
    let said = rtq.ok(&["status", &second]);
    assert!(said.contains("--estimator-shell: 1m 31s"), "{said}");

    // It is kept when the task is added again, until a time is given.
    let again = rtq.ok(&["resubmit", &second, "--env", "MARK=here"]);
    assert_eq!(status(&again)["expected_secs"], 91);
    let timed = rtq.ok(&["resubmit", &again, "--estimate", "5m"]);
    let view = status(&timed);
    assert_eq!(view["expected_secs"], 300);
    assert!(view["own_estimates"]["estimator_secs"].is_null());

    let both = rtq.run(&[
        "submit",
        "--estimate",
        "1m",
        "--estimator-shell",
        line,
        "--shell",
        "echo",
    ]);
    assert!(!both.status.success());
}

#[test]
fn a_task_is_added_when_its_estimator_does_not_help() {
    let rtq = Rtq::new("bad-estimator");
    let silent = script(&rtq, "silent", "exit /b 0", "exit 0");
    let failing = script(&rtq, "failing", "echo 90\r\nexit /b 1", "echo 90; exit 1");
    let wordy = script(&rtq, "wordy", "echo 90s", "echo 90s");
    let missing = rtq.home.join("missing").display().to_string();
    for (path, warns) in [
        (silent, false),
        (failing, true),
        (wordy, true),
        (missing, true),
    ] {
        // Quoted, as the temporary folder may have a space in it.
        let line = format!("\"{path}\"");
        let out = rtq.run(&["submit", "--estimator-shell", &line, "--shell", "echo"]);
        assert!(out.status.success(), "{line}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(said.contains("no estimate from"), warns, "{said}");
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let view: serde_json::Value =
            serde_json::from_str(&rtq.ok(&["status", &id, "--json"])).unwrap();
        assert!(view["own_estimates"]["estimator_secs"].is_null());
        assert_ne!(view["source"], "estimator");
    }
}

#[test]
fn the_web_page_compares_a_resubmitted_task_with_the_old_one() {
    let rtq = Rtq::new("compare");
    let blocker = rtq.ok(&["submit", "--shell", &sleep_command(30)]);
    rtq.until(&blocker, "running");
    let old = rtq.ok(&[
        "submit",
        "--env",
        "MARK=one",
        "--secret-env",
        "HUSH=before",
        "--secret-env",
        "QUIET=still",
        "--shell",
        "echo old",
    ]);
    let new = rtq.ok(&[
        "resubmit",
        &old,
        "--env",
        "MARK=two",
        "--secret-env",
        "HUSH=after",
    ]);
    let address = rtq.ok(&["web", "--print"]);
    let address = address
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    let get = |id: &str| -> serde_json::Value {
        let mut stream = TcpStream::connect(&address).unwrap();
        write!(
            stream,
            "GET /api/compare/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(!answer.contains("before") && !answer.contains("after\""));
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    };

    let answer = get(&new);
    let row = |group: &str, name: &str| {
        let rows = answer[group].as_array().unwrap();
        rows.iter().find(|r| r["name"] == name).unwrap().clone()
    };
    assert_eq!(row("asked", "Command")["differs"], false);
    assert_eq!(row("variables", "MARK")["old"], "one");
    assert_eq!(row("variables", "MARK")["new"], "two");
    assert_eq!(row("variables", "HUSH")["new"], "**** (changed)");
    assert_eq!(row("variables", "QUIET")["differs"], false);
    assert_eq!(row("went", "State")["old"], "cancelled");
    assert_eq!(row("went", "State")["new"], "queued");

    // There is nothing to compare a task with that was not resubmitted.
    assert!(get(&old).is_null());
}

#[test]
fn an_unsupported_config_version_leaves_a_way_out() {
    let rtq = Rtq::new("config-version");
    let config = rtq.home.join("config.toml");
    let shown = rtq.ok(&["config"]);
    assert!(shown.lines().any(|line| line == "version = 1"), "{shown}");

    // `rtq stop` below waits for this one to end.
    let id = rtq.ok(&["submit", "--shell", &sleep_command(10)]);
    let waiting = rtq.ok(&["submit", "--shell", &sleep_command(10)]);
    rtq.until(&id, "running");
    let newer = "version = 2\nweb_port = 0\n";
    std::fs::write(&config, newer).unwrap();

    for args in [
        &["config"][..],
        &["config", "set", "aging", "2"],
        &["submit", "--", "echo"],
    ] {
        let out = rtq.run(args);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?}");
        assert!(error.contains("config version 2 of"), "{args:?}: {error}");
    }
    // The running rtq goes on, and nothing happens to its tasks.
    assert_eq!(rtq.state(&id), "running");
    assert_eq!(rtq.state(&waiting), "queued");
    rtq.ok(&["logs", &id]);
    rtq.ok(&["cancel", &waiting]);
    rtq.ok(&["stop", "--yes"]);
    assert_eq!(std::fs::read_to_string(&config).unwrap(), newer);

    // Without a background process too.
    rtq.ok(&["stop"]);
    rtq.ok(&["logs", &id]);
    rtq.ok(&["cancel", &id]);
    rtq.ok(&["--help"]);
    rtq.ok(&["--version"]);
    assert!(!rtq.run(&["start"]).status.success());
}

#[test]
fn settings_are_not_saved_under_an_older_running_rtq() {
    let rtq = Rtq::new("config-older-daemon");
    rtq.ok(&["start"]);
    let config = rtq.home.join("config.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    // As an rtq from before the versions writes it.
    let daemon = rtq.home.join("daemon.json");
    let written = std::fs::read(&daemon).unwrap();
    let mut info: serde_json::Value = serde_json::from_slice(&written).unwrap();
    info.as_object_mut().unwrap().remove("config_version");
    std::fs::write(&daemon, info.to_string()).unwrap();

    let out = rtq.run(&["config", "set", "aging", "2"]);
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(error.contains("restart rtq first"), "{error}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

    std::fs::write(&daemon, written).unwrap();
    rtq.ok(&["config", "set", "aging", "2"]);
    let after = std::fs::read_to_string(&config).unwrap();
    assert!(after.starts_with("version = 1\n"), "{after}");
}

fn own_log(rtq: &Rtq) -> String {
    std::fs::read_to_string(rtq.home.join("logs/rtq.log")).unwrap_or_default()
}

/// Waits for what the background process writes a moment later.
fn until_logged(rtq: &Rtq, wanted: &str) {
    let started = Instant::now();
    while !own_log(rtq).contains(wanted) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no '{wanted}' in:\n{}",
            own_log(rtq)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn rtqs_own_log_says_what_rtq_did_and_survives_a_restart() {
    let rtq = Rtq::new("own-log");
    rtq.ok(&["run", "--shell", "echo hi"]);
    rtq.ok(&["config", "set", "aging", "2"]);
    until_logged(&rtq, "info setting aging changed from '1' to '2'");
    // A save that fails is one of the things that was lost before.
    std::fs::write(rtq.home.join("history.jsonl.bak"), "").unwrap();
    std::fs::remove_file(rtq.home.join("history.jsonl")).unwrap();
    std::fs::create_dir(rtq.home.join("history.jsonl")).unwrap();
    rtq.ok(&["run", "--shell", "echo again"]);
    until_logged(&rtq, "warning cannot write history: ");
    std::fs::write(rtq.home.join("config.toml"), "web_port = 0\naging = \n").unwrap();
    until_logged(&rtq, "warning cannot read the settings: ");
    std::fs::write(rtq.home.join("config.toml"), "web_port = 0\n").unwrap();
    until_logged(&rtq, "info the settings can be read again");
    rtq.ok(&["stop", "--yes"]);
    rtq.ok(&["start"]);
    until_logged(&rtq, "info rtq is stopping");

    let log = own_log(&rtq);
    for part in [
        "info rtq started, with its web page on port ",
        "info task 1 added",
        "info task 1 started",
        "info task 1 finished: succeeded",
    ] {
        assert!(log.contains(part), "{part}: {log}");
    }
    assert_eq!(log.matches("info rtq started").count(), 2, "{log}");
    for line in log.lines() {
        // A date, a time, and then what happened.
        let (date, rest) = line.split_once(' ').unwrap();
        let (time, rest) = rest.split_once(' ').unwrap();
        assert!(date.len() == 10 && time.len() == 8, "{line}");
        assert!(
            ["info ", "warning ", "error "]
                .iter()
                .any(|level| rest.starts_with(level)),
            "{line}"
        );
    }
}

#[test]
fn rtqs_own_log_leaves_out_commands_variables_and_output() {
    let rtq = Rtq::new("own-log-secrets");
    let words = ("[qxz]{12}", any::<bool>(), any::<bool>());
    // Each case starts programs, so fewer are tried than usual.
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(16)
    };
    TestRunner::new(config)
        .run(&words, |(word, fails, missing)| {
            let env = format!("WORD={word}");
            let line = format!("echo {word} && exit {}", u8::from(fails));
            let mut args = vec!["run", "--name", &word, "--env", &env];
            // A program that is not there cannot start, and the reason names it.
            if missing {
                args.extend(["--", &word]);
            } else {
                args.extend(["--shell", &line]);
            }
            rtq.run(&args);
            prop_assert!(!own_log(&rtq).contains(&word), "{}", own_log(&rtq));
            Ok(())
        })
        .unwrap();
    assert!(own_log(&rtq).contains("task 1 added"));
}

#[test]
fn the_web_page_follows_rtqs_own_log_over_rotations() {
    let rtq = Rtq::new("own-log-web");
    // A few lines to a log.
    rtq.ok(&["config", "set", "rtq_log_mb", "0.0002"]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let get = |query: &str, host: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/rtq-log{query} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    assert!(get("", "attacker.example").starts_with("HTTP/1.1 403"));
    let mut query = String::new();
    let mut seen = String::new();
    let mut read = || {
        let answer = get(&query, address);
        let body = answer.split_once("\r\n\r\n").unwrap().1;
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(json["dir"].as_str().unwrap().ends_with("logs"), "{json}");
        query = format!("?file={}&offset={}", json["file"], json["offset"]);
        seen.push_str(json["text"].as_str().unwrap());
        seen.clone()
    };
    for id in 1..=6 {
        rtq.ok(&["run", "--shell", "echo hi"]);
        let wanted = format!("task {id} finished");
        let started = Instant::now();
        while !read().contains(&wanted) {
            assert!(started.elapsed() < Duration::from_secs(20), "no {wanted}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // Each task once, though the log was rotated many times in between.
    assert_eq!(seen.matches("task 1 added").count(), 1, "{seen}");
    assert_eq!(seen.matches("task 6 added").count(), 1, "{seen}");
    assert!(rtq.home.join("logs/rtq.3.log").exists());
    // What `Show older` asks for reaches back over all of them.
    let end = get("", address);
    let body = end.split_once("\r\n\r\n").unwrap().1;
    let end: serde_json::Value = serde_json::from_str(body).unwrap();
    let query = format!(
        "?before_file={}&before_offset={}",
        end["file"], end["offset"]
    );
    let older = get(&query, address);
    let body = older.split_once("\r\n\r\n").unwrap().1;
    let older: serde_json::Value = serde_json::from_str(body).unwrap();
    let text = older["text"].as_str().unwrap();
    assert!(
        text.contains("task 1 added") && text.contains("task 6 added"),
        "{older}"
    );
    assert_eq!(older["older"], false, "{older}");

    // Keeping fewer needs a yes, as it deletes.
    let refused = rtq.run(&["config", "set", "rtq_log_keep", "1"]);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(121), "{said}");
    assert!(said.contains("of rtq will be deleted"), "{said}");
    rtq.ok(&["config", "set", "rtq_log_keep", "1", "--yes"]);
    let started = Instant::now();
    while std::fs::read_dir(rtq.home.join("logs")).unwrap().count() > 2 {
        assert!(started.elapsed() < Duration::from_secs(20), "not deleted");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(unix)]
#[test]
fn the_queue_folder_is_closed_to_other_users() {
    use std::os::unix::fs::PermissionsExt;

    let rtq = Rtq::new("private");
    std::fs::set_permissions(&rtq.home, std::fs::Permissions::from_mode(0o755)).unwrap();
    rtq.ok(&["run", "--shell", "echo secret"]);
    let mode = std::fs::metadata(&rtq.home).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
}

/// Ctrl-C and a closing terminal signal a whole process group, which must not
/// take the background process or its tasks with it.
#[cfg(target_os = "linux")]
#[test]
fn a_task_keeps_running_when_the_group_of_its_submitter_is_killed() {
    use std::os::unix::process::CommandExt;

    let rtq = Rtq::new("group");
    let mut submit = Command::new("sh");
    // The shell stays in its group until the whole group is killed.
    submit
        .args(["-c", "\"$0\" submit --shell 'sleep 30'; sleep 30"])
        .arg(env!("CARGO_BIN_EXE_rtq"))
        .current_dir(&rtq.home)
        .env("RTQ_HOME", &rtq.home)
        .env("RTQ_NO_TRAY", "1")
        .stdout(Stdio::piped())
        .process_group(0);
    let mut shell = submit.spawn().unwrap();
    let mut id = String::new();
    BufReader::new(shell.stdout.take().unwrap())
        .read_line(&mut id)
        .unwrap();
    let id = id.trim();
    rtq.until(id, "running");

    let kill = format!("kill -KILL -{}", shell.id());
    let killed = Command::new("sh").args(["-c", &kill]).status().unwrap();
    assert!(killed.success());
    shell.wait().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(rtq.state(id), "running");
    rtq.ok(&["cancel", id]);
}

/// Starts `rtq stop --for-update` and returns once the background process has
/// taken it.
fn stopping_for_update(rtq: &Rtq) -> Child {
    let child = rtq
        .command(&["stop", "--for-update"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while
        serde_json::from_str::<serde_json::Value>(&rtq.ok(&["list", "--json"])).unwrap()["stopping"]
            .is_null()
    {
        assert!(started.elapsed() < Duration::from_secs(20), "no stop");
        std::thread::sleep(Duration::from_millis(100));
    }
    child
}

/// Fails the test, instead of hanging it, when the command does not end.
fn ended(mut child: Child) -> Output {
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "did not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

/// `start` and `web` start nothing while rtq is down for an update.
fn refuses_to_start(rtq: &Rtq) {
    for args in [&["start"][..], &["web", "--print"]] {
        let out = rtq.run(args);
        assert_eq!(out.status.code(), Some(121), "{args:?}");
        assert!(
            said(&out).contains("rtq is being updated"),
            "{}",
            said(&out)
        );
        assert!(said(&out).contains("--end-update"), "{}", said(&out));
    }
    assert!(!rtq.home.join("daemon.json").exists());
}

#[test]
fn tasks_added_during_an_update_are_kept_and_run_after_it() {
    let rtq = Rtq::new("update");
    let running = rtq.ok(&["submit", "--shell", &until_go()]);
    rtq.until(&running, "running");
    let piped = |args: &[&str]| {
        let mut command = rtq.command(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    let waiter = piped(&["wait", &running]);
    let listener = piped(&["events"]);
    let stop = stopping_for_update(&rtq);

    // While the last task still runs.
    let out = rtq.run(&["submit", "--shell", "echo early"]);
    assert!(out.status.success());
    assert!(said(&out).contains("after the update"), "{}", said(&out));
    let early = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(rtq.ok(&["list"]).contains("rtq is being updated"));
    let out = rtq.run(&["start"]);
    assert!(said(&out).contains("being updated"), "{}", said(&out));
    assert_eq!(rtq.state(&running), "running");

    std::fs::write(rtq.home.join("go"), "").unwrap();
    let stopped = ended(stop);
    assert!(stopped.status.success(), "{}", said(&stopped));
    assert!(
        said(&stopped).contains("--end-update"),
        "{}",
        said(&stopped)
    );
    assert_eq!(ended(waiter).status.code(), Some(0));
    let listened = ended(listener);
    assert_eq!(listened.status.code(), Some(121), "{}", said(&listened));
    refuses_to_start(&rtq);

    // After rtq has stopped.
    let late = rtq.ok(&["submit", "--shell", "echo late"]);
    let after = rtq.ok(&["submit", "--after", &early, "--shell", "echo after"]);
    let dropped = rtq.ok(&["submit", "--shell", "echo dropped"]);
    rtq.ok(&["cancel", &dropped]);
    let again = rtq.ok(&["resubmit", &late]);
    let out = rtq.run(&["run", "--shell", "echo run"]);
    assert_eq!(out.status.code(), Some(124), "{}", said(&out));
    assert!(said(&out).contains("after the update"), "{}", said(&out));
    assert_eq!(rtq.run(&["wait", &after]).status.code(), Some(124));
    assert_eq!(ended(piped(&["events"])).status.code(), Some(121));
    refuses_to_start(&rtq);
    assert_eq!([rtq.state(&early), rtq.state(&after)], ["queued"; 2]);

    rtq.ok(&["start", "--end-update"]);
    rtq.ok(&["wait", &early, &after, &again]);
    assert_eq!(rtq.state(&late), "cancelled");
    assert_eq!(rtq.state(&dropped), "cancelled");
}

#[test]
fn an_update_can_be_taken_back_while_rtq_still_runs() {
    let rtq = Rtq::new("update-back");
    let running = rtq.ok(&["submit", "--shell", &until_go()]);
    rtq.until(&running, "running");
    let stop = stopping_for_update(&rtq);
    assert!(rtq.ok(&["start", "--end-update"]).contains("taken back"));
    let out = ended(stop);
    assert_eq!(out.status.code(), Some(121), "{}", said(&out));
    std::fs::write(rtq.home.join("go"), "").unwrap();
    rtq.ok(&["run", "--shell", "echo goes on"]);
}

/// What an update by hand does, with a copy of the program in place of the
/// installed one. Windows refuses to write a program that runs.
#[test]
fn the_program_can_be_replaced_during_an_update() {
    let rtq = Rtq::new("update-replace");
    let real = env!("CARGO_BIN_EXE_rtq");
    let installed = rtq.home.join(Path::new(real).file_name().unwrap());
    std::fs::copy(real, &installed).unwrap();
    let copy = |args: &[&str]| {
        let mut command = Command::new(&installed);
        command
            .args(args)
            .current_dir(&rtq.home)
            .env("RTQ_HOME", &rtq.home)
            .env("RTQ_NO_TRAY", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    let done = |args: &[&str]| ended(copy(args));

    assert!(done(&["submit", "--shell", &until_go()]).status.success());
    rtq.until("1", "running");
    assert!(done(&["submit", "--shell", "echo next"]).status.success());
    let waiter = copy(&["wait", "2"]);
    let listener = copy(&["events"]);
    std::fs::write(rtq.home.join("go"), "").unwrap();
    // The next task may start before the stop arrives.
    let stopped = done(&["stop", "--for-update"]);
    assert!(stopped.status.success(), "{}", said(&stopped));

    done(&["submit", "--shell", "echo during"]);
    done(&["start"]);
    done(&["web", "--print"]);
    done(&["run", "--shell", "echo also"]);
    ended(waiter);
    ended(listener);
    // The system may hold on to a program for a moment after it has ended.
    let started = Instant::now();
    while let Err(e) = std::fs::copy(real, &installed) {
        assert!(started.elapsed() < Duration::from_secs(5), "locked: {e}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!rtq.home.join("daemon.json").exists());
    assert!(done(&["start", "--end-update"]).status.success());
    rtq.ok(&["wait", "3", "4"]);
    // It runs the copy, which the folder is removed with.
    rtq.ok(&["stop", "--force", "--clear"]);
}

#[test]
fn a_forgotten_update_does_not_block_the_queue() {
    let rtq = Rtq::new("update-forgotten");
    rtq.ok(&["stop", "--for-update"]);
    refuses_to_start(&rtq);
    // As it is after enough time.
    std::fs::write(rtq.home.join("update.json"), "{\"since_ms\":0}").unwrap();
    let out = rtq.run(&["run", "--shell", "echo again"]);
    assert!(out.status.success(), "{}", said(&out));
    assert!(!said(&out).contains("being updated"), "{}", said(&out));
    assert!(!rtq.home.join("update.json").exists());
}

#[derive(Debug, Clone)]
enum DuringUpdate {
    Submit,
    After(usize),
    Run,
    Cancel(usize),
    Resubmit(usize),
    Start,
    Web,
    Wait(usize),
    StopAgain,
}

#[test]
fn whatever_is_done_during_an_update_starts_nothing_and_loses_no_task() {
    use DuringUpdate as Do;

    let step = prop_oneof![
        3 => Just(Do::Submit),
        1 => any::<usize>().prop_map(Do::After),
        1 => Just(Do::Run),
        2 => any::<usize>().prop_map(Do::Cancel),
        1 => any::<usize>().prop_map(Do::Resubmit),
        1 => Just(Do::Start),
        1 => Just(Do::Web),
        1 => any::<usize>().prop_map(Do::Wait),
        1 => Just(Do::StopAgain),
    ];
    // Each case starts programs, so fewer are tried than usual.
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(8)
    };
    let steps = proptest::collection::vec(step, 1..12);
    TestRunner::new(config)
        .run(&steps, |steps| {
            let rtq = Rtq::new("update-any");
            rtq.ok(&["submit", "--shell", "echo first"]);
            rtq.ok(&["wait", "1"]);
            rtq.ok(&["stop", "--for-update"]);
            // The tasks that are to run afterwards, and those that are not.
            // One that waits for a cancelled task is cancelled with it.
            let mut waiting: Vec<(String, Option<String>)> = Vec::new();
            let mut cancelled: Vec<String> = Vec::new();
            // Those that are part of a chain, also when the rest of it has been
            // cancelled.
            let mut chained: Vec<String> = Vec::new();
            let mut next = 2;
            let line = "echo ran";
            for step in steps {
                let pick = |i: usize, of: &[(String, Option<String>)]| {
                    of.get(i % of.len().max(1)).map(|(id, _)| id.clone())
                };
                let cancel = |id: &str,
                              waiting: &mut Vec<(String, Option<String>)>,
                              cancelled: &mut Vec<String>| {
                    let mut gone = vec![id.to_string()];
                    while let Some(id) = gone.pop() {
                        waiting.retain(|(other, _)| *other != id);
                        for (other, after) in waiting.iter() {
                            if after.as_ref() == Some(&id) {
                                gone.push(other.clone());
                            }
                        }
                        cancelled.push(id);
                    }
                };
                match step {
                    Do::Submit => {
                        let id = rtq.ok(&["submit", "--shell", line]);
                        prop_assert_eq!(&id, &next.to_string());
                        waiting.push((id, None));
                        next += 1;
                    }
                    Do::After(i) => {
                        let Some(first) = pick(i, &waiting) else {
                            continue;
                        };
                        let id = rtq.ok(&["submit", "--after", &first, "--shell", line]);
                        chained.extend([first.clone(), id.clone()]);
                        waiting.push((id, Some(first)));
                        next += 1;
                    }
                    Do::Run => {
                        let out = rtq.run(&["run", "--shell", line]);
                        prop_assert_eq!(out.status.code(), Some(124), "{}", said(&out));
                        waiting.push((next.to_string(), None));
                        next += 1;
                    }
                    Do::Cancel(i) => {
                        let Some(id) = pick(i, &waiting) else {
                            continue;
                        };
                        rtq.ok(&["cancel", &id]);
                        cancel(&id, &mut waiting, &mut cancelled);
                    }
                    Do::Resubmit(i) => {
                        // One that is part of a chain brings the rest with it.
                        let alone: Vec<(String, Option<String>)> = waiting
                            .iter()
                            .filter(|(id, _)| !chained.contains(id))
                            .cloned()
                            .collect();
                        let Some(id) = pick(i, &alone) else {
                            continue;
                        };
                        let new = rtq.ok(&["resubmit", &id]);
                        cancel(&id, &mut waiting, &mut cancelled);
                        waiting.push((new, None));
                        next += 1;
                    }
                    Do::Start => prop_assert_eq!(rtq.run(&["start"]).status.code(), Some(121)),
                    Do::Web => prop_assert_eq!(rtq.run(&["web"]).status.code(), Some(121)),
                    Do::Wait(i) => {
                        let Some(id) = pick(i, &waiting) else {
                            continue;
                        };
                        prop_assert_eq!(rtq.run(&["wait", &id]).status.code(), Some(124));
                    }
                    Do::StopAgain => {
                        rtq.ok(&["stop"]);
                    }
                }
                prop_assert!(!rtq.home.join("daemon.json").exists());
                for (id, _) in &waiting {
                    prop_assert_eq!(rtq.state(id), "queued");
                }
            }
            rtq.ok(&["start", "--end-update"]);
            for (id, _) in &waiting {
                rtq.until(id, "succeeded");
            }
            for id in &cancelled {
                prop_assert_eq!(rtq.state(id), "cancelled");
            }
            Ok(())
        })
        .unwrap();
}

/// What a folder and those in it hold.
fn contents(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut all = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => all.extend(contents(&path)),
            false => all.push((path.clone(), std::fs::read(path).unwrap())),
        }
    }
    all.sort();
    all
}

#[test]
fn check_passes_what_rtq_wrote_and_names_what_is_damaged_since() {
    let rtq = Rtq::new("check");
    std::fs::write(rtq.home.join(".rtq.env"), "NAME=value\n").unwrap();
    std::fs::write(rtq.home.join(".rtq-deny"), "never\n").unwrap();
    rtq.ok(&["config", "set", "keep_history", "100"]);
    let line = "echo one && echo two";
    rtq.ok(&["run", "--shell", line, "--estimator-shell", "echo 5"]);
    // While rtq runs, which holds some of its files locked.
    let passed = rtq.run(&["check"]);
    assert!(passed.status.success(), "{passed:?}");
    assert!(String::from_utf8_lossy(&passed.stdout).starts_with("rtq can read all of "));
    rtq.ok(&["stop"]);
    let before = contents(&rtq.home);
    let report: serde_json::Value = serde_json::from_str(&rtq.ok(&["check", "--json"])).unwrap();
    assert_eq!(report["problems"], serde_json::json!([]));
    assert_eq!(contents(&rtq.home), before);

    std::fs::write(rtq.home.join("tasks/1/task.json"), "hunter2").unwrap();
    let failed = rtq.run(&["check"]);
    assert_eq!(failed.status.code(), Some(121));
    let said = String::from_utf8_lossy(&failed.stdout);
    assert_eq!(
        said.trim(),
        "tasks/1/task.json: it is not JSON (line 1, column 1)"
    );
    let said = String::from_utf8_lossy(&failed.stderr);
    assert!(said.contains("1 thing in "), "{said}");
}

#[test]
fn check_makes_no_folder() {
    let rtq = Rtq::new("check-none");
    let none = rtq.home.join("none");
    let checked = rtq.command(&["check"]).env("RTQ_HOME", &none).output();
    assert!(checked.unwrap().status.success());
    assert!(!none.exists());
}

/// The queue of an installed copy of the program, and what stands in for GitHub
/// and cargo, so that `rtq update` runs without a network.
struct Installed {
    rtq: Rtq,
    program: PathBuf,
}

/// What becomes of getting the new program, which is downloaded for a release
/// and built by the fake cargo for `--dev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Build {
    /// The program under test with a mark after it, which still runs.
    Works,
    /// The download is cut off, or the build fails.
    Fails,
    /// The download does not match its checksum. A build has none.
    Mismatch,
    /// A file that does not run.
    Broken,
}

const MARK: &[u8] = b"the next version";

/// What an update is asked for, and what GitHub says to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// `--dev`, which asks for no release.
    Dev,
    Release,
    NoRelease,
    Error,
}

/// The tag of the release that the server in place of GitHub offers.
const TAG: &str = "v9.9.9";

/// A commit that no build of the program is from.
const COMMIT: &str = "0000000000000000000000000000000000000000";

/// A server on this computer that stands in for GitHub: the latest release and
/// its files, and the commit of its tag and of `main`. It says where it is.
fn github(asked: Asked, commit: &str, program: Vec<u8>, build: Build) -> String {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}/", server.local_addr().unwrap());
    let name = rtq_core::release::program_name();
    let release = serde_json::json!({
        "tag_name": TAG,
        "assets": [
            { "name": name, "browser_download_url": format!("{url}program") },
            { "name": format!("{name}.sha256"), "browser_download_url": format!("{url}sum") },
        ],
    });
    let (status, latest) = match asked {
        Asked::Release => ("200 OK", release.to_string()),
        Asked::NoRelease => ("404 Not Found", r#"{"message":"Not Found"}"#.to_string()),
        Asked::Dev | Asked::Error => ("500 Oh", String::new()),
    };
    let checked: &[u8] = match build {
        Build::Mismatch => b"another program",
        _ => &program,
    };
    let sum: String = sha2::Sha256::digest(checked)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let sum = format!("{sum}  {name}\n");
    let commit = commit.to_string();
    // Ends with the process of the tests.
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let stream = stream.unwrap();
            let mut question = BufReader::new(&stream);
            let mut first = String::new();
            question.read_line(&mut first).unwrap();
            let mut line = String::new();
            while question.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            let path = first.split(' ').nth(1).unwrap_or_default();
            let (status, body) = match path {
                "/" => (status, latest.as_bytes()),
                "/sum" => ("200 OK", sum.as_bytes()),
                "/program" => ("200 OK", &program[..]),
                "/commits/main" => ("200 OK", commit.as_bytes()),
                _ if path == format!("/commits/{TAG}") => ("200 OK", commit.as_bytes()),
                _ => ("404 Not Found", &b""[..]),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let sent = match path == "/program" && build == Build::Fails {
                true => &body[..body.len() / 2],
                false => body,
            };
            // An update that gives up does not read all of it.
            let _ = (&stream)
                .write_all(head.as_bytes())
                .and_then(|()| (&stream).write_all(sent));
        }
    });
    url
}

impl Installed {
    fn new(test: &str) -> Installed {
        let rtq = Rtq::new(test);
        let real = env!("CARGO_BIN_EXE_rtq");
        let program = rtq.home.join(Path::new(real).file_name().unwrap());
        std::fs::copy(real, &program).unwrap();
        Installed { rtq, program }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .current_dir(&self.rtq.home)
            .env("RTQ_HOME", &self.rtq.home)
            .env("RTQ_NO_TRAY", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        ended(self.command(args).spawn().unwrap())
    }

    /// Starts `rtq update` as `asked`, with a commit that is not that of the
    /// program.
    fn update(&self, asked: Asked, build: Build) -> Child {
        self.update_to(COMMIT, asked, build)
    }

    /// Starts `rtq update` as `asked`. Without `--dev` it gets an empty `PATH`,
    /// so that it cannot use `curl`, `git`, `cargo` or a linker.
    fn update_to(&self, commit: &str, asked: Asked, build: Build) -> Child {
        let home = &self.rtq.home;
        let mut bytes = std::fs::read(env!("CARGO_BIN_EXE_rtq")).unwrap();
        if build == Build::Broken {
            bytes.clear();
        }
        bytes.extend_from_slice(MARK);
        let url = github(asked, commit, bytes.clone(), build);
        let mut command = match asked {
            Asked::Dev => {
                let new = home.join("new-program");
                std::fs::write(&new, bytes).unwrap();
                let mut command = self.command(&["update", "--dev"]);
                command.env("CARGO", fake_cargo(home, &new, build == Build::Fails));
                command
            }
            _ => {
                let mut command = self.command(&["update"]);
                command.env("PATH", "");
                command
            }
        };
        command.env("RTQ_RELEASES_URL", url).spawn().unwrap()
    }

    fn replaced(&self) -> bool {
        std::fs::read(&self.program).unwrap().ends_with(MARK)
    }

    fn running(&self) -> bool {
        !self.rtq.ok(&["list"]).contains("rtq is not running")
    }

    /// The lines about updates in rtq's own log.
    fn logged(&self) -> String {
        std::fs::read_to_string(self.rtq.home.join("logs/rtq.log"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(" update: "))
            .map(|line| format!("{line}\n"))
            .collect()
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        // The copy that may run is removed with the folder, so it has to end.
        self.rtq.run(&["stop", "--force", "--clear"]);
    }
}

/// The numbers of the step lines of an update, such as `rtq: [2/6] ...`.
fn steps_told(out: &Output) -> Vec<usize> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|line| line.strip_prefix("rtq: [")?.split_once("/6] "))
        .map(|(number, _)| number.parse().unwrap())
        .collect()
}

/// Does what `cargo install --root <folder>` does with `new` as the program.
fn fake_cargo(home: &Path, new: &Path, fails: bool) -> PathBuf {
    let name = format!("rtq{}", std::env::consts::EXE_SUFFIX);
    if cfg!(windows) {
        let path = home.join("fake-cargo.cmd");
        let text = if fails {
            "@exit /b 101\r\n".to_string()
        } else {
            format!(
                "@echo off\r\n:next\r\nif \"%~1\"==\"--root\" goto found\r\nshift\r\ngoto next\r\n\
                 :found\r\nmkdir \"%~2\\bin\" 2>nul\r\ncopy /y \"{}\" \"%~2\\bin\\{name}\" >nul\r\n",
                new.display()
            )
        };
        std::fs::write(&path, text).unwrap();
        return path;
    }
    let path = home.join("fake-cargo");
    let text = if fails {
        "#!/bin/sh\nexit 101\n".to_string()
    } else {
        format!(
            "#!/bin/sh\nwhile [ \"$1\" != --root ]; do shift; done\nmkdir -p \"$2/bin\"\n\
             cp '{}' \"$2/bin/{name}\"\nchmod +x \"$2/bin/{name}\"\n",
            new.display()
        )
    };
    // Written by another process: one that this one starts meanwhile would hold
    // the file open for writing, and Linux does not run such a file.
    let mut shell = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod +x \"$1\"", "sh"])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    shell
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(shell.wait().unwrap().success());
    path
}

#[test]
fn update_dev_replaces_the_program_once_the_running_task_has_ended() {
    let installed = Installed::new("upgrade");
    let rtq = &installed.rtq;
    let done = |args: &[&str]| {
        let out = installed.run(args);
        assert!(out.status.success(), "{args:?}: {}", said(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let running = done(&["submit", "--shell", &until_go()]);
    rtq.until(&running, "running");
    let waiting = done(&["submit", "--shell", "echo waited"]);

    let update = installed.update(Asked::Dev, Build::Works);
    let started = Instant::now();
    while
        serde_json::from_str::<serde_json::Value>(&rtq.ok(&["list", "--json"])).unwrap()["stopping"]
            .is_null()
    {
        assert!(started.elapsed() < Duration::from_secs(20), "no stop");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!installed.replaced());
    let during = done(&["submit", "--shell", "echo during"]);
    std::fs::write(rtq.home.join("go"), "").unwrap();

    let out = ended(update);
    assert!(out.status.success(), "{}", said(&out));
    let told = String::from_utf8_lossy(&out.stdout);
    assert!(told.contains("rtq updated from"), "{told}");
    // The wait is told under the step that waits, with how to give it up.
    let steps = String::from_utf8_lossy(&out.stderr);
    let mut rest = &steps[..];
    for wanted in [
        "[1/6] Looking up the newest code on main",
        "[2/6] Building the new rtq",
        "[3/6] Checking that the new rtq can read the queue",
        "[4/6] Stopping rtq",
        &format!("updating once task {running} has ended"),
        "rtq start --end-update",
        "[5/6] Trying the new rtq on a copy of the queue",
        "[6/6] Installing the new rtq and starting it",
    ] {
        let found = rest.find(wanted);
        assert!(found.is_some(), "{wanted}: {steps}");
        rest = &rest[found.unwrap() + wanted.len()..];
    }
    let logged = installed.logged();
    let waited = format!("waiting for task {running} to end");
    for wanted in [
        "to the newest code on main",
        &waited,
        "update: succeeded in ",
    ] {
        assert!(logged.contains(wanted), "{wanted}: {logged}");
    }
    assert!(installed.replaced());
    assert!(installed.running());
    rtq.ok(&["wait", &running, &waiting, &during]);
}

#[test]
fn update_installs_the_latest_release_and_says_when_there_is_none() {
    let installed = Installed::new("upgrade-release");
    let waiting = installed.run(&["stop", "--for-update"]);
    assert!(waiting.status.success(), "{}", said(&waiting));
    let id = installed.run(&["submit", "--shell", "echo waited"]);
    let id = String::from_utf8_lossy(&id.stdout).trim().to_string();

    let out = ended(installed.update(Asked::NoRelease, Build::Works));
    assert!(!out.status.success());
    let told = said(&out);
    assert!(told.contains("there is no release of rtq yet"), "{told}");
    assert!(told.contains("rtq update --dev"), "{told}");
    let logged = installed.logged();
    for wanted in [
        "by hand: stopping",
        "error update: failed",
        "no release of rtq",
    ] {
        assert!(logged.contains(wanted), "{wanted}: {logged}");
    }
    assert!(!installed.replaced());
    assert!(!installed.running());

    // At the commit of the release already, when it was built with one.
    let version = installed.run(&["--version"]);
    let version = String::from_utf8_lossy(&version.stdout);
    if let Some((_, commit)) = version.trim().trim_end_matches(')').split_once('(') {
        let update = installed.update_to(commit, Asked::Release, Build::Fails);
        let out = ended(update);
        assert!(out.status.success(), "{}", said(&out));
        let told = String::from_utf8_lossy(&out.stdout);
        let wanted = format!("is the latest release, {TAG}; it is running");
        assert!(told.contains(&wanted), "{told}");
        assert!(!installed.replaced());
        assert!(installed.running());
        installed.rtq.ok(&["wait", &id]);
        installed.run(&["stop", "--for-update"]);
    }

    // Damaged already, so they stop no update.
    let damaged = installed.rtq.home.join("tasks/99");
    std::fs::create_dir_all(&damaged).unwrap();
    std::fs::write(damaged.join("task.json"), "half").unwrap();
    std::fs::write(installed.rtq.home.join("history.jsonl"), "half\n").unwrap();

    let out = ended(installed.update(Asked::Release, Build::Works));
    assert!(out.status.success(), "{}", said(&out));
    let told = String::from_utf8_lossy(&out.stdout);
    let wanted = format!(", the latest release, {TAG}; it is running");
    assert!(told.contains(&wanted), "{told}");
    assert!(said(&out).contains("[2/6] Downloading the new rtq"));
    assert_eq!(steps_told(&out), [1, 2, 3, 4, 5, 6], "{}", said(&out));
    let logged = installed.logged();
    let release = format!("the latest release is {TAG}");
    for wanted in [&release, "update: succeeded in "] {
        assert!(logged.contains(wanted), "{wanted}: {logged}");
    }
    assert!(installed.replaced());
    assert!(installed.running());
    installed.rtq.ok(&["wait", &id]);
}

#[test]
fn whatever_becomes_of_an_update_the_queue_is_complete() {
    let strategy = (
        select(&[Asked::Dev, Asked::Release, Asked::NoRelease, Asked::Error][..]),
        select(&[Build::Works, Build::Fails, Build::Mismatch, Build::Broken][..]),
        // Whether rtq runs, or is stopped for an update by hand.
        any::<bool>(),
        0..3usize,
    );
    // Each case copies and starts programs, so fewer are tried than usual.
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(10)
    };
    TestRunner::new(config)
        .run(&strategy, |(asked, build, running, waiting)| {
            let installed = Installed::new("upgrade-any");
            let rtq = &installed.rtq;
            let done = |args: &[&str]| {
                let out = installed.run(args);
                assert!(out.status.success(), "{args:?}: {}", said(&out));
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            done(if running {
                &["start"]
            } else {
                &["stop", "--for-update"]
            });
            let ids: Vec<String> = (0..waiting)
                .map(|_| {
                    // Holds its place in the queue until the update is over.
                    done(&["submit", "--shell", &until_go()])
                })
                .collect();
            if running && let Some(first) = ids.first() {
                rtq.until(first, "running");
            }
            if !running {
                std::fs::write(rtq.home.join("go"), "").unwrap();
            }

            let update = installed.update(asked, build);
            std::fs::write(rtq.home.join("go"), "").unwrap();
            let out = ended(update);

            let found = matches!(asked, Asked::Dev | Asked::Release);
            let works = found
                && (build == Build::Works || (asked == Asked::Dev && build == Build::Mismatch));
            prop_assert_eq!(out.status.success(), works, "{}", said(&out));
            prop_assert_eq!(installed.replaced(), works);
            // Without a release the look up fails; a bad program fails to be got.
            let reached = if works {
                6
            } else if found {
                2
            } else {
                1
            };
            let steps: Vec<usize> = (1..=reached).collect();
            prop_assert_eq!(steps_told(&out), steps, "{}", said(&out));
            // One that was stopped by hand stays so when nothing was done.
            prop_assert_eq!(installed.running(), works || running);
            let logged = installed.logged();
            prop_assert_eq!(logged.contains("update: succeeded"), works, "{}", logged);
            prop_assert_eq!(logged.contains("update: failed"), !works, "{}", logged);
            if !works && !running {
                done(&["start", "--end-update"]);
                let logged = installed.logged();
                prop_assert!(
                    logged.contains("ended by `rtq start --end-update`"),
                    "{}",
                    logged
                );
            }
            for id in &ids {
                rtq.until(id, "succeeded");
            }
            Ok(())
        })
        .unwrap();
}

/// The ids `rtq search --json` answers with, in its order.
fn searched(rtq: &Rtq, words: &[&str]) -> Vec<String> {
    let mut args = vec!["search", "--json"];
    args.extend(words);
    let found: serde_json::Value = serde_json::from_str(&rtq.ok(&args)).unwrap();
    let ids = found.as_array().unwrap().iter();
    ids.map(|task| task["id"].to_string()).collect()
}

#[test]
fn search_finds_finished_and_waiting_tasks_despite_typos() {
    let rtq = Rtq::new("search");
    let libs = rtq.ok(&["submit", "--name", "build libs", "--shell", "echo one"]);
    rtq.ok(&["wait", &libs]);
    let running = rtq.ok(&["submit", "--shell", &sleep_command(600)]);
    rtq.until(&running, "running");
    let release = rtq.ok(&["submit", "--shell", "echo cargo build --release"]);

    assert_eq!(
        searched(&rtq, &["biuld", "libs"]),
        std::slice::from_ref(&libs)
    );
    assert_eq!(searched(&rtq, &["relese"]), std::slice::from_ref(&release));
    assert_eq!(
        searched(&rtq, &["--", "\"--release\""]),
        std::slice::from_ref(&release)
    );
    // Each shows it once, and keeps it once more in how it was added.
    assert_eq!(searched(&rtq, &["build"]), [release.clone(), libs.clone()]);
    assert_eq!(
        searched(&rtq, &["build", "--limit", "1"]),
        std::slice::from_ref(&release)
    );

    let shown = rtq.ok(&["search", "relese"]);
    assert!(shown.starts_with(&format!("#{release}")), "{shown}");
    assert!(shown.contains("queued at position 1"), "{shown}");
    assert_eq!(rtq.ok(&["search", "deploy"]), "No task matches \"deploy\".");
    assert!(searched(&rtq, &["deploy"]).is_empty());

    // Also without rtq running, and a search does not start it.
    rtq.ok(&["stop", "--force"]);
    assert_eq!(searched(&rtq, &["biuld", "libs"]), [libs]);
    let list = rtq.ok(&["list"]);
    assert!(list.starts_with("rtq is not running."), "{list}");
}

#[test]
fn the_web_page_searches_every_task_as_the_command_does() {
    let rtq = Rtq::new("web-search");
    let id = rtq.ok(&["submit", "--name", "build libs", "--shell", "echo one"]);
    rtq.ok(&["wait", &id]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let post = |origin: &str, body: &str| {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "POST /api/search HTTP/1.1\r\nHost: {address}\r\nOrigin: {origin}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    let own = format!("http://{address}");
    let answer = |query: &str| -> serde_json::Value {
        let answer = post(&own, &format!(r#"{{"query":"{query}"}}"#));
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        serde_json::from_str(body).unwrap()
    };

    // The oldest has the word most often in what is shown, so that the order is
    // not that of the ids, and the newest only where nothing is shown.
    let often = rtq.ok(&["submit", "--name", "kiwi kiwi", "--shell", "echo two"]);
    let once = rtq.ok(&["submit", "--name", "kiwi", "--shell", "echo three"]);
    let unshown = rtq.ok(&["submit", "--env", "FRUIT=kiwi", "--shell", "echo four"]);
    let order = [often, once, unshown];
    assert_eq!(searched(&rtq, &["kiwi"]), order);
    let found = answer("kiwi");
    let ids: Vec<String> = (found["tasks"].as_array().unwrap().iter())
        .map(|task| task["id"].to_string())
        .collect();
    assert_eq!(ids, order);

    let found = answer("biuld libs");
    assert_eq!(found["total"], 1);
    assert_eq!(found["tasks"][0]["id"].to_string(), id);
    assert_eq!(found["tasks"][0]["title"], "build libs");
    let none = answer("deploy");
    assert_eq!(none["total"], 0);
    assert_eq!(none["tasks"], serde_json::json!([]));

    let refused = post("http://attacker.example", r#"{"query":"libs"}"#);
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
    let bad = post(&own, "{}");
    assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
}

/// The ids of the tasks that the search box of the page finds for `query`.
fn page_searched(address: &str, query: &str) -> Vec<String> {
    let (status, body) = page_search(address, &serde_json::json!({ "query": query }));
    assert_eq!(status, "200", "{body}");
    ids_of(&body)
}

/// The ids in what the page was answered.
fn ids_of(answer: &str) -> Vec<String> {
    let found: serde_json::Value = serde_json::from_str(answer).unwrap();
    let tasks = found["tasks"].as_array().unwrap().iter();
    tasks.map(|task| task["id"].to_string()).collect()
}

/// The status and body that the page gets for what it sends to search.
fn page_search(address: &str, body: &serde_json::Value) -> (String, String) {
    let body = body.to_string();
    let mut stream = TcpStream::connect(address).unwrap();
    write!(
        stream,
        "POST /api/search HTTP/1.1\r\nHost: {address}\r\nOrigin: http://{address}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap();
    (status.into(), body.into())
}

/// A task is found by whatever is known about it: its number, outcome, times,
/// variables, env file and script. A hidden value finds nothing, and the page
/// finds what the command does.
#[test]
fn a_task_is_found_by_everything_known_about_it() {
    let rtq = Rtq::new("search-all");
    write_env(&rtq.home.join("build.env"), "FROM_FILE=quicksilver\n");
    let script = if cfg!(windows) { "job.cmd" } else { "job.sh" };
    let remark = if cfg!(windows) { "@rem" } else { "#" };
    let text = format!("{remark} marmalade\necho done\n");
    std::fs::write(rtq.home.join(script), text).unwrap();
    let run = if cfg!(windows) {
        ".\\job.cmd"
    } else {
        "sh job.sh"
    };
    let secret = "ωψχφυτσρ";
    let hush = format!("HUSH={secret}");
    let good = rtq.ok(&[
        "submit",
        "--env-file",
        "build.env",
        "--env",
        "COLOUR=vermilion",
        "--secret-env",
        &hush,
        "--shell",
        run,
    ]);
    rtq.ok(&["wait", &good]);
    let bad = rtq.ok(&["submit", "--shell", "exit 3"]);
    assert_eq!(rtq.run(&["wait", &bad]).status.code(), Some(3));

    let status: serde_json::Value =
        serde_json::from_str(&rtq.ok(&["status", &good, "--json"])).unwrap();
    let times = ["added_at", "started_at", "finished_at"]
        .map(|key| status[key].as_str().unwrap().to_string());
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');

    for typed in [
        "vermilion",
        "COLOUR",
        "quicksilver",
        "FROM_FILE",
        "HUSH",
        "marmalade",
        "succeeded",
    ] {
        assert_eq!(
            searched(&rtq, &[typed]),
            std::slice::from_ref(&good),
            "{typed}"
        );
        assert_eq!(
            page_searched(address, typed),
            std::slice::from_ref(&good),
            "{typed}"
        );
    }
    assert_eq!(searched(&rtq, &["failed"]), std::slice::from_ref(&bad));
    assert!(searched(&rtq, &[&bad]).contains(&bad));

    let parts = (
        0..times.len(),
        select(vec![
            (0, 7),
            (0, 10),
            (5, 7),
            (5, 10),
            (11, 16),
            (11, 19),
            (0, 19),
        ]),
        0..secret.chars().count(),
        1..5usize,
    );
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(32)
    };
    TestRunner::new(config)
        .run(&parts, |(time, (from, to), at, letters)| {
            let typed = &times[time][from..to];
            let found = searched(&rtq, &[typed]);
            prop_assert!(found.contains(&good), "{}: {:?}", typed, found);
            prop_assert_eq!(page_searched(address, typed), found, "{}", typed);

            let hidden: String = secret.chars().skip(at).take(letters).collect();
            prop_assert!(searched(&rtq, &[&hidden]).is_empty(), "{}", hidden);
            prop_assert!(page_searched(address, &hidden).is_empty(), "{}", hidden);
            Ok(())
        })
        .unwrap();

    // Also without rtq running, from the files.
    rtq.ok(&["stop", "--force"]);
    for typed in ["vermilion", "marmalade", &times[2]] {
        assert!(searched(&rtq, &[typed]).contains(&good), "{typed}");
    }
}

#[test]
fn the_command_and_the_page_read_and_or_not_and_quotes_alike() {
    let rtq = Rtq::new("search-syntax");
    let names = [
        "quince yarrow",
        "quince sorrel",
        "tansy yarrow",
        "c++ sorrel",
    ];
    let ids: Vec<String> = names
        .iter()
        .map(|name| rtq.ok(&["submit", "--name", name, "--shell", "echo done"]))
        .collect();
    rtq.ok(&["wait", ids.last().unwrap()]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');

    // Each with whether it asks for it, and whether a name has it.
    let part = (
        any::<bool>(),
        select(vec![
            "quince",
            "yarrow",
            "sorrel",
            "tansy",
            "\"quince yarrow\"",
            "\"c++\"",
        ]),
    );
    let sides = proptest::collection::vec(proptest::collection::vec(part, 1..3), 1..3);
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(32)
    };
    TestRunner::new(config)
        .run(&sides, |sides| {
            let typed: Vec<String> = sides
                .iter()
                .map(|side| {
                    let side = side
                        .iter()
                        .map(|(not, word)| format!("{}{word}", if *not { "-" } else { "" }));
                    side.collect::<Vec<_>>().join(" ")
                })
                .collect();
            let typed = typed.join("+");
            let expected: Vec<&String> = ids
                .iter()
                .zip(names)
                .filter(|(_, name)| {
                    sides.iter().any(|side| {
                        side.iter()
                            .all(|(not, word)| name.contains(word.trim_matches('"')) != *not)
                    })
                })
                .map(|(id, _)| id)
                .collect();
            let found = searched(&rtq, &["--", &typed]);
            let mut sorted: Vec<&String> = found.iter().collect();
            sorted.sort_by_key(|id| id.parse::<u64>().unwrap());
            prop_assert_eq!(sorted, expected, "{}", typed);
            prop_assert_eq!(page_searched(address, &typed), found, "{}", typed);
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_command_and_the_page_read_a_regular_expression_alike() {
    let rtq = Rtq::new("search-regex");
    let names = [
        "Quince Yarrow",
        "quince-sorrel",
        "tansy +yarrow",
        "Åke \"sorrel\"",
    ];
    let ids: Vec<String> = names
        .iter()
        .map(|name| rtq.ok(&["submit", "--name", name, "--shell", "echo done"]))
        .collect();
    rtq.ok(&["wait", ids.last().unwrap()]);
    let url = rtq.ok(&["web", "--print"]);
    let address = url.trim_start_matches("http://").trim_end_matches('/');
    let asked = |pattern: &str| {
        let body = serde_json::json!({ "query": pattern, "regex": true });
        page_search(address, &body)
    };

    // Each with the names that it matches, counted from the first.
    let patterns: [(&str, &[usize]); 8] = [
        ("quince yarrow", &[0]),
        ("-SORREL", &[1]),
        (" \\+yarrow", &[2]),
        ("\"sorrel\"", &[3]),
        ("ÅKE", &[3]),
        ("^quince\\b", &[0, 1]),
        ("y\\w+w$", &[0, 2]),
        ("tansy|sorrel", &[1, 2, 3]),
    ];
    let pairs = (select(patterns.to_vec()), select(patterns.to_vec()));
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(32)
    };
    TestRunner::new(config)
        .run(&pairs, |((one, has_one), (other, has_other))| {
            let pattern = format!("{one}|{other}");
            let expected: Vec<&String> = ids
                .iter()
                .enumerate()
                .filter(|(at, _)| has_one.contains(at) || has_other.contains(at))
                .map(|(_, id)| id)
                .collect();
            let found = searched(&rtq, &["--regex", "--", &pattern]);
            let mut sorted: Vec<&String> = found.iter().collect();
            sorted.sort_by_key(|id| id.parse::<u64>().unwrap());
            prop_assert_eq!(sorted, expected, "{}", pattern);
            let (status, body) = asked(&pattern);
            prop_assert_eq!(status, "200", "{}", body);
            prop_assert_eq!(ids_of(&body), found, "{}", pattern);
            Ok(())
        })
        .unwrap();

    // Words apart are one expression, with the space between them.
    assert_eq!(
        searched(&rtq, &["--regex", "quince", "yarrow"]),
        [ids[0].clone()]
    );
    assert!(searched(&rtq, &["--regex", "yarrow quince"]).is_empty());

    let (status, why) = asked("quince(");
    assert_eq!(status, "422", "{why}");
    assert!(why.contains("unclosed group"), "{why}");
    let refused = rtq.run(&["search", "--regex", "quince("]);
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains(why.trim()), "{said}");
    assert!(refused.stdout.is_empty());
    // Without the option it is a word like any other.
    searched(&rtq, &["quince("]);
}

#[test]
fn a_task_is_found_by_its_own_name_with_a_typo() {
    let rtq = Rtq::new("search-typo");
    let names = [
        "build libs",
        "run the tests",
        "check formatting",
        "deploy website",
        "nightly benchmarks",
    ];
    let tasks: Vec<(String, &str)> = names
        .iter()
        .map(|&name| {
            let id = rtq.ok(&["submit", "--name", name, "--shell", "echo done"]);
            (id, name)
        })
        .collect();
    let last = tasks.last().unwrap().0.clone();
    rtq.ok(&["wait", &last]);

    let typed = (
        select(tasks),
        0..4u8,
        any::<prop::sample::Index>(),
        prop::char::range('a', 'z'),
    );
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(48)
    };
    TestRunner::new(config)
        .run(&typed, |((id, name), kind, at, letter)| {
            let mut chars: Vec<char> = name.chars().collect();
            let at = at.index(chars.len() - 1);
            match kind {
                0 => {
                    chars.remove(at);
                }
                1 => chars.insert(at, letter),
                2 => chars[at] = letter,
                _ => chars.swap(at, at + 1),
            }
            let typed: String = chars.into_iter().collect();
            let found = searched(&rtq, &[&typed]);
            prop_assert_eq!(found.first(), Some(&id), "{}", typed);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_new_program_is_taken_only_when_it_answers_as_its_version() {
    use rtq_core::store::Store;
    use rtq_core::upgrade::{Source, System};

    let rtq = Rtq::new("first-start");
    let store = Store {
        home: rtq.home.clone(),
    };
    let real = Path::new(env!("CARGO_BIN_EXE_rtq"));
    // On record, as during an update, and with rtq stopped.
    rtq.ok(&["stop", "--for-update"]);

    let wrong = Source::main().first_start(&store, real, "9.9.9", true);
    let wrong = wrong.unwrap_err().to_string();
    assert!(wrong.starts_with("it answers as version '"), "{wrong}");
    assert!(rtq.ok(&["list"]).contains("rtq is not running"));

    // As the new program would be: it takes tasks and runs none.
    Source::main()
        .first_start(&store, real, rtq_core::VERSION, true)
        .unwrap();
    let id = rtq.ok(&["submit", "--shell", "echo held"]);
    std::thread::sleep(Duration::from_secs(1));
    let list = rtq.ok(&["list", "--json"]);
    assert!(list.contains("\"queued\""), "{list}");
    rtq.ok(&["start", "--end-update"]);
    rtq.until(&id, "succeeded");
}

/// A real shell runs them: one command has a box of its own, and a pipeline is
/// one command of its chain.
#[test]
fn one_command_and_a_pipeline_have_boxes() {
    let rtq = Rtq::new("boxes");
    let (one, chain) = if cfg!(windows) {
        (
            "ping -n 2 127.0.0.1",
            "ping -n 2 127.0.0.1 >nul && ping -n 2 127.0.0.1 | findstr 127",
        )
    } else {
        ("sleep 1", "sleep 1 && sleep 1 | cat")
    };
    let get = |line: &str| {
        let id = rtq.ok(&["submit", "--shell", line]);
        rtq.run(&["wait", &id]);
        let url = rtq.ok(&["web", "--print"]);
        let address = url.trim_start_matches("http://").trim_end_matches('/');
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /api/graph/{id} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let body = answer.split_once("\r\n\r\n").unwrap().1;
        serde_json::from_str::<serde_json::Value>(body).unwrap()
    };
    for (line, commands) in [(one, 1), (chain, 2)] {
        let graph = get(line);
        assert_eq!(graph["chain"], true, "{graph}");
        let boxes = graph["programs"].as_array().unwrap();
        assert_eq!(boxes.len(), commands, "{graph}");
        for command in boxes {
            assert_eq!(command["state"], "done", "{graph}");
            assert!(!command["ran_ms"].is_null(), "{graph}");
        }
    }
}

/// Every file under `folder`, with its path from `home`.
fn files_of(home: &Path, folder: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_of(home, &path, found);
        } else {
            let name = path.strip_prefix(home).unwrap();
            found.push(name.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// A file that rtq stores information in has a version, or older ones of it
/// cannot be converted. A new kind of file belongs in `formats.rs`.
#[test]
fn every_file_that_rtq_stores_has_a_version() {
    let rtq = Rtq::new("versions");
    rtq.ok(&["config", "set", "aging", "2"]);
    let write = |name: &str, text: &str| std::fs::write(rtq.home.join(name), text).unwrap();
    write("build.env", "A=b\n");
    write("deny", "never this\n");
    write("estimate.cmd", "echo 5\n");
    std::fs::create_dir_all(rtq.home.join("sub")).unwrap();
    // A script whose file only the processes can tell, for `found.json`.
    let (job, inner, lines, line) = if cfg!(windows) {
        (
            "job.cmd",
            "sub/inner.cmd",
            // With `.\`, as not every system looks for a command where it is.
            "@cd sub\r\n@cmd /c .\\inner.cmd\r\n",
            ".\\job.cmd && echo done",
        )
    } else {
        (
            "job.sh",
            "sub/inner.sh",
            "cd sub\nsh inner.sh\n",
            "sh job.sh && echo done",
        )
    };
    write(job, lines);
    write(inner, "echo inner\n");
    let estimator = if cfg!(windows) {
        "estimate.cmd"
    } else {
        "sh estimate.cmd"
    };
    let id = rtq.ok(&[
        "submit",
        "--env-file",
        "build.env",
        "--deny-file",
        "deny",
        "--estimator-shell",
        estimator,
        "--shell",
        line,
    ]);
    rtq.until(&id, "succeeded");

    // While it runs, so that `daemon.json` is there.
    let mut stored = Vec::new();
    files_of(&rtq.home, &rtq.home, &mut stored);
    let written = [
        "daemon.json",
        "history.jsonl",
        "task.json",
        "script.json",
        "estimator_script.json",
        "env_file.json",
        "refusal.json",
        "processes.json",
        "usage.json",
    ];
    for name in written {
        assert!(
            stored.iter().any(|file| file.ends_with(name)),
            "{name} is not among {stored:?}"
        );
    }
    // What the test wrote itself, a number, empty locks and plain text.
    let ours = ["build.env", "deny", "estimate.cmd", job, inner, "last_id"];
    for file in &stored {
        if ours.contains(&file.as_str()) || file.ends_with(".lock") || file.ends_with(".log") {
            continue;
        }
        let text = std::fs::read_to_string(rtq.home.join(file)).unwrap();
        if file == "config.toml" {
            assert!(text.starts_with("version = 1\n"), "{text}");
            continue;
        }
        assert!(
            file.ends_with(".json") || file.ends_with(".jsonl"),
            "a new kind of file is stored: {file}"
        );
        let first = if file.ends_with(".jsonl") {
            text.lines().next().unwrap()
        } else {
            &text
        };
        let json: serde_json::Value = serde_json::from_str(first).unwrap();
        assert_eq!(json["format_version"], 1, "{file}: {text}");
    }
}

/// An older queue is read, and what a newer rtq wrote is named and left alone.
#[test]
fn a_task_of_a_newer_rtq_is_named_and_left_as_it_is() {
    let rtq = Rtq::new("newer-task");
    let file = rtq.home.join("tasks/1/task.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let newer = r#"{"format_version":2,"id":1}"#;
    std::fs::write(&file, newer).unwrap();
    let id = rtq.ok(&["submit", "--shell", "echo hi"]);
    assert_eq!(id, "2");
    rtq.until(&id, "succeeded");
    for command in ["status", "logs", "wait", "cancel", "resubmit"] {
        let out = rtq.run(&[command, "1"]);
        assert!(!out.status.success(), "{command}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("task 1 cannot be read"), "{command}: {said}");
        assert!(said.contains("It needs a newer rtq"), "{command}: {said}");
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), newer);
    let mut logs = Vec::new();
    files_of(&rtq.home, &rtq.home.join("logs"), &mut logs);
    let said: String = logs
        .iter()
        .map(|file| std::fs::read_to_string(rtq.home.join(file)).unwrap())
        .collect();
    assert!(said.contains("left out:"), "{said}");
}
