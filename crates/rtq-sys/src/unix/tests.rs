use std::io::{BufRead, BufReader};
use std::process::{ChildStdout, ExitStatus};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use std::os::unix::process::ExitStatusExt;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;

/// No step of a test takes nearly this long unless something is broken.
const PATIENCE: Duration = Duration::from_secs(10);

/// A shell that runs `script`, with its input and output piped.
fn shell(script: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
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
fn exit_of(child: &mut Child) -> ExitStatus {
    let mut status = None;
    until(|| {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    status.expect("the process did not end")
}

fn next_line(output: &mut BufReader<ChildStdout>) -> String {
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    line.trim().to_string()
}

fn seen(pid: u32) -> Option<Seen> {
    all_processes().remove(&pid)
}

/// Ended processes stay until their parent collects them, so both count.
fn running(pid: u32) -> bool {
    seen(pid).is_some_and(|seen| !seen.ended)
}

fn pids(processes: &[Process]) -> HashSet<u32> {
    processes.iter().map(|p| p.pid).collect()
}

fn signal(target: &str) {
    Command::new("sh")
        .args(["-c", &format!("kill -KILL {target}")])
        .status()
        .unwrap();
}

/// The command line of a process that was just started, which for a moment can
/// be missing or not whole: this waits for `expected` and gives what was last
/// read.
fn settled_line(pid: u32, expected: &str) -> Option<String> {
    let mut line = None;
    until(|| {
        line = command_line(pid);
        line.as_deref() == Some(expected)
    });
    line
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn a_stat_line_is_read() {
    let stat = "41 (a ) b (c)) R 7 40 40 0 -1 4194560 1 2 3 4 10 20 30 40 20 0 1 0 500 0 0";
    let read = parse_stat(41, stat, 1000, 100).unwrap();
    assert_eq!(read.process.pid, 41);
    assert_eq!(read.process.name, "a ) b (c)");
    assert_eq!(read.process.parent, 7);
    assert_eq!(read.process.stamp, 500);
    assert_eq!(read.process.started_ms, 1_005_000);
    assert_eq!(read.process.ended_ms, None);
    assert_eq!(read.group, 40);
    assert_eq!(read.cpu_ticks, 100);
    assert!(!read.ended);
    for state in ["Z", "X"] {
        let stat = stat.replace(" R ", &format!(" {state} "));
        assert!(parse_stat(41, &stat, 0, 100).unwrap().ended);
    }
    assert!(parse_stat(41, "41 (cut) R 7 40", 0, 100).is_none());
    assert!(parse_stat(41, "", 0, 100).is_none());
}

#[test]
fn lists_and_describes_its_processes() {
    let before = now_ms();
    let (mut root, tree) = ProcessTree::spawn(&mut shell("sleep 30 & echo $!; read x")).unwrap();
    let mut output = BufReader::new(root.stdout.take().unwrap());
    let sleeper: u32 = next_line(&mut output).parse().unwrap();
    // Until it has started the program, it is still a copy of the shell.
    assert!(until(
        || seen(sleeper).is_some_and(|s| s.process.name == "sleep")
    ));

    let processes = tree.processes(&[]);
    assert_eq!(pids(&processes), HashSet::from([root.id(), sleeper]));
    let of = |pid| processes.iter().find(|p| p.pid == pid).unwrap();
    assert_eq!(of(root.id()).parent, std::process::id());
    assert_eq!(of(root.id()).name, "sh");
    assert_eq!(of(sleeper).parent, root.id());
    for process in &processes {
        assert_eq!(process.ended_ms, None);
        assert!(process.stamp >= of(root.id()).stamp);
        // The boot time is told in whole seconds.
        assert!(
            (before - 2000..=now_ms() + 2000).contains(&process.started_ms),
            "{process:?}"
        );
    }
    let members: HashSet<(u32, u64)> = tree.members_now(&[]).into_iter().collect();
    let listed = processes.iter().map(|p| (p.pid, p.stamp)).collect();
    assert_eq!(members, listed);
    // Only processes that are reported as they start are asked about.
    assert!(tree.process(root.id()).is_none());

    tree.kill();
    assert_eq!(exit_of(&mut root).signal(), Some(libc::SIGKILL));
    assert!(until(|| !running(sleeper)));
    assert!(tree.processes(&[]).is_empty());
}

#[test]
fn finds_a_process_that_left_the_group_through_its_parent() {
    let script = "setsid sleep 30 & echo $!; read x";
    let (mut root, tree) = ProcessTree::spawn(&mut shell(script)).unwrap();
    let mut output = BufReader::new(root.stdout.take().unwrap());
    let left: u32 = next_line(&mut output).parse().unwrap();
    assert!(until(|| seen(left).is_some_and(|s| s.group == left as i32)));
    assert!(pids(&tree.processes(&[])).contains(&left));

    signal(&left.to_string());
    tree.kill();
    exit_of(&mut root);
}

#[test]
fn finds_a_known_process_whose_parent_is_gone() {
    let (mut root, tree) = ProcessTree::spawn(&mut shell("read x")).unwrap();
    let mut other = shell("sleep 30 & echo $!; wait")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut output = BufReader::new(other.stdout.take().unwrap());
    let child: u32 = next_line(&mut output).parse().unwrap();
    let stamp = seen(other.id()).unwrap().process.stamp;

    assert_eq!(pids(&tree.processes(&[])), HashSet::from([root.id()]));
    // A later process with the same id is not the one that was known.
    let reused = [(other.id(), stamp + 1)];
    assert_eq!(pids(&tree.processes(&reused)), HashSet::from([root.id()]));
    let known = [(other.id(), stamp)];
    let found = pids(&tree.processes(&known));
    assert_eq!(found, HashSet::from([root.id(), other.id(), child]));

    signal(&format!("-{}", other.id()));
    exit_of(&mut other);
    tree.kill();
    exit_of(&mut root);
}

#[test]
fn leaves_the_tree_running_when_released_or_dropped() {
    for release in [true, false] {
        let (mut child, tree) = ProcessTree::spawn(&mut shell("read x")).unwrap();
        if release {
            tree.release();
        } else {
            // Goes out of scope here.
            let _tree = tree;
        }
        thread::sleep(Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none());
        drop(child.stdin.take());
        exit_of(&mut child);
    }
}

#[test]
fn counts_the_cpu_time_of_processes_that_have_ended() {
    // The work is done by a second shell, which the first then collects.
    let script = "sh -c 'i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done'; echo done; read x";
    let (mut root, tree) = ProcessTree::spawn(&mut shell(script)).unwrap();
    let mut output = BufReader::new(root.stdout.take().unwrap());
    assert_eq!(next_line(&mut output), "done");
    let time = tree.cpu_time(&[]).unwrap();
    assert!(time >= Duration::from_millis(50), "{time:?}");
    // Far more would mean that ticks were taken for something else.
    assert!(time < PATIENCE * 3, "{time:?}");

    // Ended but not collected: no longer listed, and its time still counts.
    drop(root.stdin.take());
    assert!(until(|| tree.processes(&[]).is_empty()));
    assert!(tree.cpu_time(&[]).unwrap() >= time);
    exit_of(&mut root);
    assert_eq!(tree.cpu_time(&[]), None);
}

#[test]
fn waits_for_a_change_until_woken() {
    let (mut child, tree) = ProcessTree::spawn(&mut shell("read x")).unwrap();
    let started = Instant::now();
    assert!(tree.next_change(Duration::from_millis(100)).is_none());
    assert!(started.elapsed() >= Duration::from_millis(100));

    thread::scope(|scope| {
        // Not so long that a run of cargo-mutants gives up first.
        let waiter = scope.spawn(|| tree.next_change(PATIENCE * 2));
        thread::sleep(Duration::from_millis(50));
        let woken = Instant::now();
        tree.wake();
        assert!(matches!(waiter.join().unwrap(), Some(Change::Woken)));
        // At once, not when the time given is up.
        assert!(woken.elapsed() < PATIENCE);
    });
    // It stays woken, so that a wake before the wait is not lost.
    assert!(matches!(tree.next_change(PATIENCE), Some(Change::Woken)));
    tree.kill();
    exit_of(&mut child);
}

#[test]
fn a_command_line_quotes_the_arguments_that_hold_a_space() {
    let mut command = shell("read x");
    command.args(["name", "two words", "one"]);
    let mut child = command.spawn().unwrap();
    let expected = "sh -c \"read x\" name \"two words\" one";
    assert_eq!(
        settled_line(child.id(), expected).as_deref(),
        Some(expected)
    );
    drop(child.stdin.take());
    exit_of(&mut child);
}

#[test]
fn knows_nothing_of_processes_that_do_not_exist() {
    assert_eq!(command_line(u32::MAX), None);
}

#[test]
fn starts_a_detached_process_in_a_group_of_its_own_with_no_streams() {
    let dir = std::env::temp_dir().join(format!("rtq-sys-detached-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mut command = shell(
        "read -r pid name state parent group rest < /proc/$$/stat; \
         echo $pid $group $(readlink /proc/$$/fd/0) $(readlink /proc/$$/fd/2) > told; \
         mv told done",
    );
    command.current_dir(&dir);
    let mut child = spawn_detached(command).unwrap();
    child.wait().unwrap();
    assert!(until(|| dir.join("done").exists()));
    let told = fs::read_to_string(dir.join("done")).unwrap();
    let told: Vec<&str> = told.split_whitespace().collect();
    assert_eq!(told[0], told[1], "it does not lead its group");
    assert_eq!(told[2..], ["/dev/null", "/dev/null"]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn has_no_window_to_handle() {
    run_message_loop(10, || panic!("there are no messages"));
}

mod properties {
    use super::*;

    /// Each node is a shell that starts a `sleep` and a shell for each of its
    /// children.
    #[derive(Clone, Debug)]
    struct Node(Vec<Node>);

    impl Node {
        fn script(&self) -> String {
            let children: String = self
                .0
                .iter()
                .map(|child| format!("( {} ) & ", child.script()))
                .collect();
            // The `:` keeps the shell from becoming the `sleep`.
            format!("{children}sleep 30; :")
        }

        fn size(&self) -> usize {
            1 + self.0.iter().map(Node::size).sum::<usize>()
        }
    }

    fn any_tree() -> impl Strategy<Value = Node> {
        Just(Node(Vec::new())).prop_recursive(3, 8, 3, |child| {
            prop::collection::vec(child, 0..=3).prop_map(Node)
        })
    }

    fn few_cases() -> TestRunner {
        TestRunner::new(ProptestConfig {
            cases: 12,
            failure_persistence: None,
            ..ProptestConfig::default()
        })
    }

    #[test]
    fn every_process_of_any_tree_is_listed_and_killed() {
        few_cases()
            .run(&any_tree(), |node| {
                let (mut root, tree) = ProcessTree::spawn(&mut shell(&node.script())).unwrap();
                let size = node.size();
                let complete = until(|| {
                    let found = tree.processes(&[]);
                    found.len() == 2 * size
                        && found.iter().filter(|p| p.name == "sleep").count() == size
                });
                let found = tree.processes(&[]);
                tree.kill();
                exit_of(&mut root);
                prop_assert!(complete, "{:?}", found);

                let all = pids(&found);
                for process in &found {
                    let outside = !all.contains(&process.parent);
                    prop_assert_eq!(outside, process.pid == root.id(), "{:?}", process);
                }
                prop_assert!(until(|| found.iter().all(|p| !running(p.pid))));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_command_line_tells_every_argument() {
        let arguments = prop::collection::vec("[a-z0-9 ();&|$=-]{0,8}", 0..6);
        few_cases()
            .run(&arguments, |arguments| {
                let mut command = shell("read x");
                command.args(["name"]).args(&arguments);
                let mut child = command.spawn().unwrap();
                let mut expected = "sh -c \"read x\" name".to_string();
                for argument in &arguments {
                    expected.push(' ');
                    if argument.contains(' ') {
                        expected += &format!("\"{argument}\"");
                    } else {
                        expected += argument;
                    }
                }
                let line = settled_line(child.id(), &expected);
                drop(child.stdin.take());
                exit_of(&mut child);

                prop_assert_eq!(line, Some(expected));
                Ok(())
            })
            .unwrap();
    }

    proptest! {
        #[test]
        fn a_stat_line_with_any_name_reads_back(
            name in "\\PC{0,15}|[() ]{0,15}",
            parent: u32,
            group: i32,
            stamp in 0..1u64 << 40,
            ticks: [u32; 4],
        ) {
            let [a, b, c, d] = ticks;
            let stat = format!(
                "9 ({name}) S {parent} {group} 0 0 0 0 0 0 0 0 {a} {b} {c} {d} 20 0 1 0 {stamp} 0"
            );
            let read = parse_stat(9, &stat, 0, 100).unwrap();
            prop_assert_eq!(read.process.name, name);
            prop_assert_eq!(read.process.parent, parent);
            prop_assert_eq!(read.group, group);
            prop_assert_eq!(read.process.stamp, stamp);
            prop_assert_eq!(read.cpu_ticks, ticks.map(u64::from).iter().sum::<u64>());
        }

        #[test]
        fn any_stat_line_is_read_without_a_panic(stat in "\\PC{0,80}") {
            parse_stat(1, &stat, 0, 100);
        }
    }
}

#[test]
fn a_local_time_ends_with_the_year_9999() {
    // The first of June, so that no zone moves it into another year.
    let year = |ms| local_time(ms).map(|time| time.year);
    assert_eq!(year(253_383_811_200_000), Some(9999));
    assert_eq!(year(253_415_347_200_000), None);
}
