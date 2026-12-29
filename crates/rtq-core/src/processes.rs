//! The tree of processes a task has started, built from repeated looks at
//! which processes it has.

use std::collections::{HashMap, HashSet};

use rtq_sys::Process;
use serde::{Deserialize, Serialize};

use crate::model::{HIDDEN, Spec, is_secret_name};

/// A build can start far more, and the tree is kept on disk and sent to the
/// page.
const MAX_PROCESSES: usize = 2000;
/// In characters. Compilers are given very long command lines.
const MAX_COMMAND: usize = 2000;
/// A shorter value would match by chance all over a command line.
const MIN_SECRET: usize = 4;

/// One process a task started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub pid: u32,
    /// The place in the list of the process that started this one.
    pub parent: Option<usize>,
    pub name: String,
    /// Empty if it could not be read.
    pub command: String,
    pub started_ms: u64,
    /// When it was first seen to be gone.
    pub ended_ms: Option<u64>,
    /// It was still running when the task finished.
    #[serde(default)]
    pub left_running: bool,
}

/// The processes of a task, each after the one that started it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub processes: Vec<Entry>,
    /// Some were left out, as there were too many.
    pub limit_reached: bool,
    /// How many were reported to start, but were gone before anything could be
    /// read about them.
    #[serde(default)]
    pub unread: u32,
}

/// Builds the tree of one running task.
pub(crate) struct Tracker {
    pub tree: Tree,
    /// Every process in the list: id and stamp, to its place.
    places: HashMap<(u32, u64), usize>,
    /// The processes that have not ended: id and stamp, to the place in the list.
    live: HashMap<(u32, u64), usize>,
    /// The latest process with each id, to find parents by.
    by_pid: HashMap<u32, usize>,
    secrets: Vec<String>,
}

impl Tracker {
    pub fn new(spec: &Spec) -> Tracker {
        let secret = |name: &String| {
            is_secret_name(name) || spec.set_env.get(name).is_some_and(|v| v == HIDDEN)
        };
        let secrets = spec
            .env
            .iter()
            .flatten()
            .filter(|(name, value)| secret(name) && value.len() >= MIN_SECRET)
            .map(|(_, value)| value.clone())
            .collect();
        Tracker {
            tree: Tree::default(),
            places: HashMap::new(),
            live: HashMap::new(),
            by_pid: HashMap::new(),
            secrets,
        }
    }

    /// The processes to ask about again.
    pub fn known(&self) -> Vec<(u32, u64)> {
        self.live.keys().copied().collect()
    }

    /// Takes in one look: `found` is every process of the task there is now.
    pub fn update(
        &mut self,
        now: u64,
        mut found: Vec<Process>,
        command_of: impl Fn(u32) -> Option<String>,
    ) {
        // Parents before their children.
        found.sort_by_key(|p| (p.stamp, p.pid));
        let there: HashSet<(u32, u64)> = found.iter().map(|p| (p.pid, p.stamp)).collect();
        for process in found {
            self.add(process, &command_of);
        }
        self.live.retain(|key, place| {
            let stays = there.contains(key);
            if !stays {
                self.tree.processes[*place].ended_ms = Some(now);
            }
            stays
        });
    }

    /// Takes in one process, new or seen before.
    pub fn add(&mut self, process: Process, command_of: impl Fn(u32) -> Option<String>) {
        let key = (process.pid, process.stamp);
        if let Some(&place) = self.places.get(&key) {
            // A process seen before it ran its program, as can happen on Linux,
            // changes its name when it does.
            let entry = &self.tree.processes[place];
            // Windows no longer gives the name of a process that is exiting,
            // while it still counts as running. The one read before stands.
            let name = if process.name.is_empty() {
                entry.name.clone()
            } else {
                process.name
            };
            if self.live.contains_key(&key) && (entry.name != name || entry.command.is_empty()) {
                let command = self.hide(command_of(process.pid));
                let entry = &mut self.tree.processes[place];
                entry.name = name;
                if !command.is_empty() {
                    entry.command = command;
                }
            }
            return;
        }
        if self.tree.processes.len() >= MAX_PROCESSES {
            self.tree.limit_reached = true;
            return;
        }
        // The id of a parent that has ended may belong to a newer process.
        let parent = self
            .by_pid
            .get(&process.parent)
            .copied()
            .filter(|&at| self.tree.processes[at].started_ms <= process.started_ms);
        let place = self.tree.processes.len();
        // Once it has ended, its id may lead to another process.
        let command = match process.ended_ms {
            Some(_) => String::new(),
            None => self.hide(command_of(process.pid)),
        };
        self.tree.processes.push(Entry {
            pid: process.pid,
            parent,
            name: process.name,
            command,
            started_ms: process.started_ms,
            ended_ms: process.ended_ms,
            left_running: false,
        });
        self.places.insert(key, place);
        self.by_pid.insert(process.pid, place);
        if process.ended_ms.is_none() {
            self.live.insert(key, place);
        }
    }

    /// The process with this id has been reported to have ended.
    pub fn ended(&mut self, now: u64, pid: u32) {
        self.live.retain(|key, place| {
            let ended = key.0 == pid;
            if ended {
                self.tree.processes[*place].ended_ms = Some(now);
            }
            !ended
        });
    }

    /// A process was reported to start, but nothing could be read about it.
    pub fn missed(&mut self) {
        self.tree.unread = self.tree.unread.saturating_add(1);
    }

    /// The task has finished. What still runs is either left behind, or, when
    /// rtq ended the task, ended with it.
    pub fn finish(&mut self, now: u64, ended_by_rtq: bool) {
        for (_, place) in self.live.drain() {
            let entry = &mut self.tree.processes[place];
            if ended_by_rtq {
                entry.ended_ms = Some(now);
            } else {
                entry.left_running = true;
            }
        }
    }

    /// A command line as it may be kept: without the values that are secret,
    /// and not too long.
    fn hide(&self, command: Option<String>) -> String {
        let mut command = command.unwrap_or_default();
        // Before it is cut, so that no half of a secret is left.
        for secret in &self.secrets {
            command = command.replace(secret, HIDDEN);
        }
        if let Some((end, _)) = command.char_indices().nth(MAX_COMMAND) {
            command.truncate(end);
            command.push('…');
        }
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(pid: u32, parent: u32, started_ms: u64, name: &str) -> Process {
        Process {
            pid,
            parent,
            stamp: started_ms,
            started_ms,
            ended_ms: None,
            name: name.into(),
        }
    }

    fn look(tracker: &mut Tracker, now: u64, found: Vec<Process>) {
        tracker.update(now, found, |pid| Some(format!("run {pid}")));
    }

    fn parents(tracker: &Tracker) -> Vec<(u32, Option<u32>)> {
        let all = &tracker.tree.processes;
        all.iter()
            .map(|e| (e.pid, e.parent.map(|at| all[at].pid)))
            .collect()
    }

    #[test]
    fn processes_keep_their_parent_and_get_an_end_when_gone() {
        let mut tracker = Tracker::new(&Spec::default());
        // The child is listed first, and the root has a parent outside the task.
        look(
            &mut tracker,
            50,
            vec![process(2, 1, 20, "b"), process(1, 99, 10, "a")],
        );
        look(
            &mut tracker,
            60,
            vec![process(1, 99, 10, "a"), process(3, 2, 55, "c")],
        );
        assert_eq!(parents(&tracker), [(1, None), (2, Some(1)), (3, Some(2))]);
        let ends: Vec<_> = tracker.tree.processes.iter().map(|e| e.ended_ms).collect();
        assert_eq!(ends, [None, Some(60), None]);

        tracker.finish(70, false);
        let left: Vec<_> = tracker
            .tree
            .processes
            .iter()
            .map(|e| e.left_running)
            .collect();
        assert_eq!(left, [true, false, true]);
    }

    #[test]
    fn a_reused_id_is_a_new_process_and_not_an_older_ones_parent() {
        let mut tracker = Tracker::new(&Spec::default());
        look(&mut tracker, 20, vec![process(1, 9, 10, "a")]);
        look(&mut tracker, 40, vec![process(1, 9, 30, "other")]);
        // Started before the new holder of id 1, so that is not its parent.
        look(&mut tracker, 50, vec![process(2, 1, 25, "b")]);
        assert_eq!(tracker.tree.processes.len(), 3);
        assert_eq!(tracker.tree.processes[2].parent, None);
    }

    #[test]
    fn a_reported_process_is_listed_once_and_one_already_gone_keeps_its_end() {
        let mut tracker = Tracker::new(&Spec::default());
        let run = |_| Some("run".to_string());
        tracker.add(process(1, 9, 10, "a"), run);
        let gone = Process {
            ended_ms: Some(14),
            ..process(2, 1, 12, "b")
        };
        tracker.add(gone, |_| panic!("its id may be another's by now"));
        look(&mut tracker, 20, vec![process(1, 9, 10, "a")]);
        tracker.ended(30, 1);
        // Reported after the look that already saw the end.
        tracker.add(process(1, 9, 10, "a"), run);

        let ends: Vec<_> = tracker.tree.processes.iter().map(|e| e.ended_ms).collect();
        assert_eq!(ends, [Some(30), Some(14)]);
        assert_eq!(parents(&tracker), [(1, None), (2, Some(1))]);
    }

    #[test]
    fn a_new_name_reads_the_command_line_again() {
        let mut tracker = Tracker::new(&Spec::default());
        tracker.update(1, vec![process(1, 9, 1, "sh")], |_| Some("sh -c x".into()));
        tracker.update(2, vec![process(1, 9, 1, "sleep")], |_| {
            Some("sleep 1".into())
        });
        assert_eq!(tracker.tree.processes.len(), 1);
        assert_eq!(tracker.tree.processes[0].command, "sleep 1");
    }

    #[test]
    fn a_process_seen_again_under_the_same_name_is_not_read_again() {
        let mut tracker = Tracker::new(&Spec::default());
        look(&mut tracker, 1, vec![process(1, 9, 1, "a")]);
        tracker.update(2, vec![process(1, 9, 1, "a")], |_| Some("later".into()));
        assert_eq!(tracker.tree.processes[0].command, "run 1");
    }

    #[test]
    fn only_processes_that_have_not_ended_are_asked_about_again() {
        let mut tracker = Tracker::new(&Spec::default());
        look(
            &mut tracker,
            50,
            vec![process(2, 1, 20, "b"), process(3, 1, 30, "c")],
        );
        let known = |tracker: &Tracker| {
            let mut known = tracker.known();
            known.sort();
            known
        };
        assert_eq!(known(&tracker), [(2, 20), (3, 30)]);

        tracker.ended(60, 2);
        assert_eq!(known(&tracker), [(3, 30)]);
        let ends: Vec<_> = tracker.tree.processes.iter().map(|e| e.ended_ms).collect();
        assert_eq!(ends, [Some(60), None]);
    }

    #[test]
    fn each_process_that_could_not_be_read_is_counted() {
        let mut tracker = Tracker::new(&Spec::default());
        tracker.missed();
        tracker.missed();
        assert_eq!(tracker.tree.unread, 2);
    }

    #[test]
    fn a_name_that_can_no_longer_be_read_is_kept() {
        let mut tracker = Tracker::new(&Spec::default());
        tracker.update(1, vec![process(1, 9, 1, "cmd.exe")], |_| {
            Some("cmd /c x".into())
        });
        tracker.update(2, vec![process(1, 9, 1, "")], |_| None);
        let entry = &tracker.tree.processes[0];
        assert_eq!(
            (entry.name.as_str(), entry.command.as_str()),
            ("cmd.exe", "cmd /c x")
        );
    }

    #[test]
    fn secrets_are_hidden_before_a_long_command_is_cut() {
        let env = [
            ("API_TOKEN", "s3cr3t-value"),
            ("HUSH", "quiet-one"),
            ("HOME", "/home/me"),
        ]
        .map(|(n, v)| (n.to_string(), v.to_string()));
        let spec = Spec {
            env: Some(env.into()),
            set_env: [("HUSH".to_string(), HIDDEN.to_string())].into(),
            ..Spec::default()
        };
        let tracker = Tracker::new(&spec);
        assert_eq!(
            tracker.hide(Some("x s3cr3t-value quiet-one /home/me".into())),
            "x **** **** /home/me"
        );
        let padding = "é".repeat(MAX_COMMAND - 3);
        let cut = tracker.hide(Some(format!("{padding}s3cr3t-value and more")));
        assert_eq!(cut, format!("{padding}***…"));
    }

    #[test]
    fn processes_over_the_limit_are_left_out_and_said_to_be() {
        let mut tracker = Tracker::new(&Spec::default());
        let many = (0..MAX_PROCESSES as u32 + 1)
            .map(|n| process(n + 1, 0, u64::from(n), "a"))
            .collect();
        look(&mut tracker, 1, many);
        assert_eq!(tracker.tree.processes.len(), MAX_PROCESSES);
        assert!(tracker.tree.limit_reached);
    }
}
