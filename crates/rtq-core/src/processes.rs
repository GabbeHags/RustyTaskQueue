//! The tree of processes a task has started, built from repeated looks at
//! which processes it has.

use std::collections::{HashMap, HashSet};

use rtq_sys::Process;
use serde::{Deserialize, Serialize};

use crate::graph::is_shell;
use crate::model::{Asked, HIDDEN, is_secret_name};

/// A build starts thousands. Past this the record would take too long to read.
const MAX_PROCESSES: usize = 100_000;
/// Shells are still kept past the limit, up to this many in all: they run the
/// scripts, which the graph is made of.
const MAX_WITH_SHELLS: usize = 110_000;
/// In characters. Compilers are given very long command lines.
const MAX_COMMAND: usize = 2000;
/// The record is kept on disk and in memory. Once its command lines take this
/// many bytes, the long ones are cut shorter.
const MAX_TEXT: usize = 32 << 20;
/// In characters. Still enough to say which script or program it is.
const SHORT_COMMAND: usize = 300;
/// The page shows this many processes of one parent at a time.
const PER_LEVEL: usize = 200;
/// How far the page is sent down a row of processes with one child each.
const FOLLOWED: usize = 32;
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
    /// Some command lines were cut shorter than usual, to save space.
    #[serde(default)]
    pub cut: bool,
}

/// Some of the processes that one process started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    /// The place in the list of that process; `None` for those with no parent.
    pub under: Option<usize>,
    /// How many of them come before the ones wanted.
    pub from: usize,
}

#[derive(Debug, Serialize)]
pub struct Shown {
    /// The place in the list.
    pub at: usize,
    /// How many processes it started.
    pub children: usize,
    #[serde(flatten)]
    pub entry: Entry,
}

#[derive(Debug, Serialize)]
pub struct Level {
    pub under: Option<usize>,
    /// How many there are in all.
    pub count: usize,
    pub from: usize,
    pub processes: Vec<Shown>,
}

/// The parts of a tree that the page shows: all of it can be too much for it.
#[derive(Debug, Serialize)]
pub struct View {
    pub total: usize,
    pub per_level: usize,
    pub limit_reached: bool,
    pub cut: bool,
    pub unread: u32,
    pub levels: Vec<Level>,
}

impl Tree {
    /// Those with no parent, those asked for, and, down from a process that is
    /// alone on its level, what it started: the page shows that without a click.
    pub fn view(&self, asked: &[Ask]) -> View {
        // Place 0 is for those with no parent.
        let mut children = vec![Vec::new(); self.processes.len() + 1];
        for (at, entry) in self.processes.iter().enumerate() {
            let under = entry.parent.map_or(0, |parent| parent + 1);
            if let Some(list) = children.get_mut(under) {
                list.push(at);
            }
        }
        let mut wanted: Vec<Ask> = vec![Ask {
            under: None,
            from: 0,
        }];
        for ask in asked {
            match wanted.iter_mut().find(|w| w.under == ask.under) {
                Some(found) => found.from = ask.from,
                None => wanted.push(*ask),
            }
        }
        let level = |Ask { under, from }: Ask| {
            let list = children.get(under.map_or(0, |at| at.saturating_add(1)))?;
            // Past the end is the last part, which a running task keeps adding to.
            let from = from.min(list.len().saturating_sub(1) / PER_LEVEL * PER_LEVEL);
            let processes = list
                .iter()
                .skip(from)
                .take(PER_LEVEL)
                .map(|&at| Shown {
                    at,
                    children: children[at + 1].len(),
                    entry: self.processes[at].clone(),
                })
                .collect();
            Some(Level {
                under,
                count: list.len(),
                from,
                processes,
            })
        };
        // What a process that is alone on its level started, if not asked for.
        let below = |above: &Level| match &above.processes[..] {
            [only] if above.count == 1 && only.children > 0 => Some(Ask {
                under: Some(only.at),
                from: 0,
            })
            .filter(|next| wanted.iter().all(|w| w.under != next.under)),
            _ => None,
        };
        // `take` ends it, whatever a damaged file says about who started whom.
        let levels = wanted
            .iter()
            .flat_map(|&ask| {
                std::iter::successors(level(ask), |above| below(above).and_then(level))
                    .take(FOLLOWED + 1)
            })
            .collect();
        View {
            total: self.processes.len(),
            per_level: PER_LEVEL,
            limit_reached: self.limit_reached,
            cut: self.cut,
            unread: self.unread,
            levels,
        }
    }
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
    /// The bytes of the command lines kept so far.
    text: usize,
    /// The limits, apart so that tests need not reach the real ones.
    most: usize,
    most_with_shells: usize,
    most_text: usize,
}

impl Tracker {
    pub fn new(asked: &impl Asked) -> Tracker {
        let spec = asked.spec();
        let secret = |name: &String| {
            is_secret_name(name) || spec.set_env.get(name).is_some_and(|v| v == HIDDEN)
        };
        let secrets = asked
            .env()
            .into_iter()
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
            text: 0,
            most: MAX_PROCESSES,
            most_with_shells: MAX_WITH_SHELLS,
            most_text: MAX_TEXT,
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
                self.tree.processes[place].name = name;
                if !command.is_empty() {
                    self.text -= self.tree.processes[place].command.len();
                    self.tree.processes[place].command = self.fit(command);
                }
            }
            return;
        }
        let listed = self.tree.processes.len();
        let shell = listed < self.most_with_shells
            && is_shell(&process.name)
            && self.by_pid.contains_key(&process.parent);
        if listed >= self.most && !shell {
            self.tree.limit_reached = true;
            // Or an older process with this id would be taken for the parent
            // of what this one starts.
            self.by_pid.remove(&process.pid);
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
            None => {
                let command = self.hide(command_of(process.pid));
                self.fit(command)
            }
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

    /// Cuts a command line shorter if the record has little room left, and
    /// counts it.
    fn fit(&mut self, mut command: String) -> String {
        if self.text + command.len() > self.most_text
            && let Some((end, _)) = command.char_indices().nth(SHORT_COMMAND)
        {
            command.truncate(end);
            command.push('…');
            self.tree.cut = true;
        }
        self.text += command.len();
        command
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
    use crate::model::Spec;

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
        let mut tracker = Tracker::new(&crate::model::Submission::default());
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
        let mut tracker = Tracker::new(&crate::model::Submission::default());
        look(&mut tracker, 20, vec![process(1, 9, 10, "a")]);
        look(&mut tracker, 40, vec![process(1, 9, 30, "other")]);
        // Started before the new holder of id 1, so that is not its parent.
        look(&mut tracker, 50, vec![process(2, 1, 25, "b")]);
        assert_eq!(tracker.tree.processes.len(), 3);
        assert_eq!(tracker.tree.processes[2].parent, None);
    }

    #[test]
    fn a_reported_process_is_listed_once_and_one_already_gone_keeps_its_end() {
        let mut tracker = Tracker::new(&crate::model::Submission::default());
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
        let mut tracker = Tracker::new(&crate::model::Submission::default());
        tracker.update(1, vec![process(1, 9, 1, "sh")], |_| Some("sh -c x".into()));
        tracker.update(2, vec![process(1, 9, 1, "sleep")], |_| {
            Some("sleep 1".into())
        });
        assert_eq!(tracker.tree.processes.len(), 1);
        assert_eq!(tracker.tree.processes[0].command, "sleep 1");
    }

    #[test]
    fn a_process_seen_again_under_the_same_name_is_not_read_again() {
        let mut tracker = Tracker::new(&crate::model::Submission::default());
        look(&mut tracker, 1, vec![process(1, 9, 1, "a")]);
        tracker.update(2, vec![process(1, 9, 1, "a")], |_| Some("later".into()));
        assert_eq!(tracker.tree.processes[0].command, "run 1");
    }

    #[test]
    fn only_processes_that_have_not_ended_are_asked_about_again() {
        let mut tracker = Tracker::new(&crate::model::Submission::default());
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
        let mut tracker = Tracker::new(&crate::model::Submission::default());
        tracker.missed();
        tracker.missed();
        assert_eq!(tracker.tree.unread, 2);
    }

    #[test]
    fn a_name_that_can_no_longer_be_read_is_kept() {
        let mut tracker = Tracker::new(&crate::model::Submission::default());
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
            set_env: [("HUSH".to_string(), HIDDEN.to_string())].into(),
            ..Spec::default()
        };
        let tracker = Tracker::new(&crate::testing::with_env(spec, env.into()));
        assert_eq!(
            tracker.hide(Some("x s3cr3t-value quiet-one /home/me".into())),
            "x **** **** /home/me"
        );
        let padding = "é".repeat(MAX_COMMAND - 3);
        let cut = tracker.hide(Some(format!("{padding}s3cr3t-value and more")));
        assert_eq!(cut, format!("{padding}***…"));
    }

    /// A tracker that keeps at most `most` processes, or `with_shells`.
    fn small(most: usize, with_shells: usize) -> Tracker {
        Tracker {
            most,
            most_with_shells: with_shells,
            ..Tracker::new(&crate::model::Submission::default())
        }
    }

    #[test]
    fn a_task_may_start_far_more_than_a_few_thousand_processes() {
        let mut tracker = Tracker::new(&crate::model::Submission::default());
        let many = (0..MAX_PROCESSES as u32 + 1)
            .map(|n| process(n + 1, 0, u64::from(n), "a"))
            .collect();
        tracker.update(1, many, |_| None);
        assert_eq!(tracker.tree.processes.len(), 100_000);
        assert!(tracker.tree.limit_reached);
    }

    #[test]
    fn past_the_limit_only_shells_below_a_listed_process_are_kept() {
        let mut tracker = small(2, 3);
        look(
            &mut tracker,
            1,
            vec![process(1, 0, 1, "cmd.exe"), process(2, 1, 2, "a")],
        );
        assert!(!tracker.tree.limit_reached);
        look(
            &mut tracker,
            2,
            vec![
                process(3, 1, 3, "b"),
                // Its parent was left out.
                process(4, 3, 4, "cmd.exe"),
                process(5, 1, 5, "sh"),
                // No room left, even for a shell.
                process(6, 1, 6, "sh"),
            ],
        );
        assert_eq!(parents(&tracker), [(1, None), (2, Some(1)), (5, Some(1))]);
        assert!(tracker.tree.limit_reached);
    }

    #[test]
    fn a_process_left_out_hides_the_older_one_with_its_id() {
        let mut tracker = small(2, 3);
        look(
            &mut tracker,
            1,
            vec![process(1, 0, 1, "a"), process(2, 1, 2, "b")],
        );
        look(
            &mut tracker,
            2,
            vec![process(1, 0, 3, "a"), process(9, 1, 4, "sh")],
        );
        assert_eq!(tracker.tree.processes.len(), 2);
    }

    #[test]
    fn long_commands_are_cut_shorter_once_the_record_is_large() {
        let mut tracker = Tracker {
            most_text: 700,
            ..Tracker::new(&crate::model::Submission::default())
        };
        let long = |_| Some("x".repeat(500));
        tracker.add(process(1, 0, 1, "a"), long);
        assert!(!tracker.tree.cut);
        tracker.add(process(2, 0, 2, "b"), long);
        tracker.add(process(3, 0, 3, "c"), |_| Some("short".into()));
        let lengths: Vec<_> = tracker
            .tree
            .processes
            .iter()
            .map(|e| e.command.chars().count())
            .collect();
        assert_eq!(lengths, [500, SHORT_COMMAND + 1, 5]);
        assert!(tracker.tree.cut);
    }

    #[test]
    fn a_command_that_just_fits_is_not_cut() {
        let mut tracker = Tracker {
            most_text: 600,
            ..Tracker::new(&crate::model::Submission::default())
        };
        tracker.add(process(1, 0, 1, "a"), |_| Some("x".repeat(100)));
        tracker.add(process(2, 0, 2, "b"), |_| Some("y".repeat(500)));
        assert_eq!(tracker.tree.processes[1].command.len(), 500);
        assert!(!tracker.tree.cut);
    }

    #[test]
    fn a_task_has_room_for_thousands_of_long_commands() {
        let mut tracker = Tracker::new(&crate::model::Submission::default());
        for pid in 1..=16_000 {
            let long = |_| Some("x".repeat(MAX_COMMAND));
            tracker.add(process(pid, 0, u64::from(pid), "a"), long);
        }
        assert!(!tracker.tree.cut);
    }

    #[test]
    fn a_command_read_again_gives_back_the_room_of_the_old_one() {
        let mut tracker = Tracker {
            most_text: 700,
            ..Tracker::new(&crate::model::Submission::default())
        };
        tracker.update(1, vec![process(1, 0, 1, "a")], |_| Some("x".repeat(500)));
        tracker.update(2, vec![process(1, 0, 1, "b")], |_| Some("y".repeat(600)));
        assert!(!tracker.tree.cut);
        assert_eq!(tracker.text, 600);
    }

    fn view_of(parents: &[Option<usize>], asked: &[(Option<usize>, usize)]) -> View {
        let tree = Tree {
            processes: parents
                .iter()
                .map(|&parent| Entry {
                    pid: 1,
                    parent,
                    name: "a".into(),
                    command: String::new(),
                    started_ms: 0,
                    ended_ms: None,
                    left_running: false,
                })
                .collect(),
            ..Tree::default()
        };
        let asked: Vec<Ask> = asked
            .iter()
            .map(|&(under, from)| Ask { under, from })
            .collect();
        tree.view(&asked)
    }

    /// Each level as its parent, count, start and the places shown.
    fn levels(view: &View) -> Vec<(Option<usize>, usize, usize, Vec<usize>)> {
        view.levels
            .iter()
            .map(|l| {
                let shown = l.processes.iter().map(|p| p.at).collect();
                (l.under, l.count, l.from, shown)
            })
            .collect()
    }

    #[test]
    fn a_view_follows_lone_processes_and_holds_what_is_asked_for() {
        // 0 started 1, which started 2 and 3; 3 started 4.
        let parents = [None, Some(0), Some(1), Some(1), Some(3)];
        let followed = [
            (None, 1, 0, vec![0]),
            (Some(0), 1, 0, vec![1]),
            (Some(1), 2, 0, vec![2, 3]),
        ];
        assert_eq!(levels(&view_of(&parents, &[])), followed);
        let view = view_of(&parents, &[(Some(3), 0), (Some(99), 0)]);
        assert_eq!(levels(&view)[3], (Some(3), 1, 0, vec![4]));
        assert_eq!(view.levels.len(), 4);
        assert_eq!(view.total, 5);
        let below = &view.levels.iter().find(|l| l.under == Some(1)).unwrap();
        let children: Vec<_> = below.processes.iter().map(|p| p.children).collect();
        assert_eq!(children, [0, 1]);
    }

    #[test]
    fn a_long_level_is_shown_in_parts() {
        let parents = vec![None; PER_LEVEL * 2 + 1];
        let part = |from| {
            let view = view_of(&parents, &[(None, from)]);
            let level = &view.levels[0];
            (level.from, level.processes.len(), level.processes[0].at)
        };
        assert_eq!(part(0), (0, PER_LEVEL, 0));
        assert_eq!(part(PER_LEVEL), (PER_LEVEL, PER_LEVEL, PER_LEVEL));
        assert_eq!(part(usize::MAX), (PER_LEVEL * 2, 1, PER_LEVEL * 2));
    }

    #[test]
    fn a_long_row_of_lone_processes_is_followed_only_so_far() {
        let parents: Vec<_> = (0usize..100).map(|at| at.checked_sub(1)).collect();
        assert_eq!(view_of(&parents, &[]).levels.len(), FOLLOWED + 1);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;

    const NAMES: &[&str] = &["cmd.exe", "rustc.exe", "sh"];

    proptest! {
        /// Whatever starts and ends, under whatever limits: the record stays
        /// within them, each process is listed after its parent, and the page
        /// reaches every one of them exactly once, part by part.
        #[test]
        fn every_recorded_process_is_reached_through_the_parts(
            // For each process: which of the earlier ids started it, its name,
            // and whether all before it have ended.
            started in proptest::collection::vec(
                (0usize..5, 0..NAMES.len(), proptest::bool::weighted(0.1)), 1..700),
            most in 1usize..600,
            shells in 0usize..50,
        ) {
            let mut tracker = Tracker {
                most,
                most_with_shells: most + shells,
                most_text: 1000,
                ..Tracker::new(&crate::model::Submission::default())
            };
            let mut live = Vec::new();
            for (at, &(back, name, ended)) in started.iter().enumerate() {
                if ended {
                    live.clear();
                }
                let pid = at as u32 + 1;
                live.push((pid, pid.saturating_sub(back as u32), at as u64, name));
                let found = live
                    .iter()
                    .map(|&(pid, parent, at, name)| Process {
                        pid,
                        parent,
                        stamp: at,
                        started_ms: at,
                        ended_ms: None,
                        name: NAMES[name].into(),
                    })
                    .collect();
                tracker.update(at as u64, found, |_| Some("x".repeat(400)));
            }
            let tree = &tracker.tree;
            let count = tree.processes.len();
            prop_assert!(count <= most + shells);
            prop_assert_eq!(tree.limit_reached, count < started.len());
            for (at, entry) in tree.processes.iter().enumerate() {
                prop_assert!(entry.parent.is_none_or(|parent| parent < at));
            }

            let mut reached = vec![0; count];
            let mut waiting = vec![None];
            while let Some(under) = waiting.pop() {
                let mut from = 0;
                loop {
                    let view = tree.view(&[Ask { under, from }]);
                    let level = view.levels.iter().find(|l| l.under == under).unwrap();
                    prop_assert!(level.processes.len() <= PER_LEVEL);
                    for shown in &level.processes {
                        reached[shown.at] += 1;
                        prop_assert_eq!(shown.entry.parent, under);
                        if shown.children > 0 {
                            waiting.push(Some(shown.at));
                        }
                    }
                    from += PER_LEVEL;
                    if from >= level.count {
                        break;
                    }
                }
            }
            prop_assert_eq!(reached, vec![1; count]);
        }
    }
}
