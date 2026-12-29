//! Finding tasks by words that may be misspelled or cut short. No side effects.
//!
//! Written here because the common fuzzy matchers only allow letters to be left
//! out, so they would not find `build` by `biuld`.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use crate::model::{Priority, Task, format_secs};

/// What is typed past this many characters is not searched for.
const LONGEST_QUERY: usize = 200;

/// How close a task is to what was typed. The smallest is the closest, and the
/// fields count in the order they are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Closeness {
    typos: usize,
    /// Neither the name nor the command is exactly what was typed.
    partly: bool,
    /// 0 for each word found as a whole word, 1 at the start of one, 2 inside one.
    place: usize,
    /// 0 for each word found in the name or number, then 1 in the command, 2
    /// the branch, 3 a folder, 4 the rest of what the queue view shows, 5 the
    /// rest of the task and 6 what is kept of it.
    field: usize,
}

/// The field rank from which on the queue view does not show a thing. A word
/// has to be there as typed: a typo is only made up for in what can be seen.
const UNSHOWN: usize = 5;

/// The field rank of what is kept of a task in files of its own.
const KEPT: usize = 6;

/// What is kept of a task in files of its own, such as its scripts and its env
/// file. It is long, so a word has to be there as typed: with typos almost any
/// word would be found in it.
#[derive(Debug, Default)]
pub struct Kept(Vec<String>);

impl Kept {
    pub fn new(texts: impl IntoIterator<Item = String>) -> Kept {
        // A script that many call is kept once for each.
        let texts: BTreeSet<String> = texts
            .into_iter()
            .map(|text| text.chars().flat_map(char::to_lowercase).collect())
            .collect();
        Kept(texts.into_iter().collect())
    }

    /// Where the word is best found, as in `Closeness::place`.
    fn place(&self, word: &str) -> Option<usize> {
        let in_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let places = self.0.iter().flat_map(|text| {
            text.match_indices(word).map(move |(at, _)| {
                if in_word(text[..at].chars().next_back()) {
                    2
                } else {
                    usize::from(in_word(text[at + word.len()..].chars().next()))
                }
            })
        });
        let mut best = None;
        for place in places {
            best = Some(best.map_or(place, |least: usize| least.min(place)));
            // None is better, so a long text is not read to its end.
            if place == 0 {
                break;
            }
        }
        best
    }
}

/// The tasks that match `query`, the closest first and among equals the newest.
/// Every word of it has to be in something known about a task, in any case of
/// letters. In what the queue view shows of one, longer words may have a few
/// typos. `kept` gives what is kept of a
/// task apart from the task itself.
pub fn find<'a, 'k>(
    query: &str,
    tasks: impl IntoIterator<Item = &'a Task>,
    kept: impl Fn(u64) -> Option<&'k Kept>,
) -> Vec<u64> {
    let query: String = query.chars().take(LONGEST_QUERY).collect();
    let words: Vec<Vec<char>> = query.split_whitespace().map(lower).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let phrase = words.join(&' ');
    let mut found: Vec<(Closeness, Reverse<u64>)> = tasks
        .into_iter()
        .filter_map(|task| {
            let closeness = closeness(&words, &phrase, task, kept(task.id))?;
            Some((closeness, Reverse(task.id)))
        })
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, Reverse(id))| id).collect()
}

fn lower(text: &str) -> Vec<char> {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Everything a task says about itself, each with its field rank. No value of a
/// variable that the task only inherited is here: it was not set for the task,
/// may be secret and is gone once the task has finished.
fn fields(task: &Task) -> Vec<(usize, String)> {
    let spec = &task.spec;
    let mut fields = vec![
        (0, format!("#{}", task.id)),
        (1, spec.command_line()),
        (3, spec.cwd.clone()),
        (4, task.state.label().into()),
    ];
    fields.extend(spec.name.clone().map(|name| (0, name)));
    fields.extend(spec.branch.clone().map(|branch| (2, branch)));
    fields.extend(spec.worktree.clone().map(|folder| (3, folder)));

    fields.extend(task.exit_code.map(|code| (4, format!("exit {code}"))));
    fields.extend(task.note.clone().map(|note| (4, note)));
    fields.extend(spec.needs.iter().map(|need| (4, need.label().into())));
    fields.extend(task.finished_text().map(|time| (4, time)));
    let mut rest = vec![task.added_text(), spec.key.clone()];
    match spec.priority {
        // Only a low priority is shown.
        Priority::Low => fields.push((4, "low priority".into())),
        Priority::Normal => rest.push("normal".into()),
    }
    rest.extend(task.started_text());
    // Those of a task that has yet to end change from one moment to the next.
    if task.state.is_finished() {
        let waited_until = task.started_ms.or(task.finished_ms);
        rest.extend(
            waited_until.map(|end| format_secs(end.saturating_sub(task.submitted_ms) / 1000)),
        );
        rest.extend(task.run_secs(0).map(format_secs));
    }
    let own = task.own_estimates.unwrap_or_default();
    rest.extend(
        [
            spec.estimate_secs,
            own.history_secs,
            own.estimator_secs,
            own.scripts_secs,
            own.scripts_at_least_secs,
        ]
        .into_iter()
        .flatten()
        .map(format_secs),
    );
    for script in &task.script_estimates {
        rest.push(script.path.clone());
        rest.push(format_secs(script.ms / 1000));
    }
    rest.extend(spec.estimator_shell.clone());
    rest.extend(spec.rtq_command.clone());
    for (name, value) in spec.rtq_options.iter().flatten() {
        rest.push(format!("{name} {value}"));
    }
    rest.extend(spec.after.map(|id| format!("#{id}")));
    rest.extend(spec.resubmit_of.map(|id| format!("#{id}")));
    for (name, value) in &spec.set_env {
        rest.push(format!("{name}={value}"));
    }
    for (name, folder) in &spec.prepended {
        rest.push(format!("{name}={folder}"));
    }
    rest.extend(spec.changed_secrets.iter().flatten().cloned());
    fields.extend(rest.into_iter().map(|text| (UNSHOWN, text)));
    fields
}

/// Whether `word` is the whole name of a variable the task was given. Only as a
/// whole: nearly every task has the same inherited ones, such as `CARGO_HOME`,
/// which would otherwise be found by every `cargo`.
fn names_a_variable(word: &[char], task: &Task) -> bool {
    let spec = &task.spec;
    spec.env
        .iter()
        .flat_map(|env| env.keys())
        .chain(&spec.env_names)
        .any(|name| lower(name) == word)
}

fn closeness(
    words: &[Vec<char>],
    phrase: &[char],
    task: &Task,
    kept: Option<&Kept>,
) -> Option<Closeness> {
    let fields: Vec<(usize, Vec<char>)> = fields(task)
        .into_iter()
        .map(|(rank, text)| (rank, lower(&text)))
        .collect();
    let id = lower(&task.id.to_string());
    let partly = phrase.strip_prefix(&['#']).unwrap_or(phrase) != id
        && fields
            .iter()
            .all(|(rank, text)| *rank > 1 || text != phrase);
    let by_words = words.iter().try_fold(
        Closeness {
            typos: 0,
            partly,
            place: 0,
            field: 0,
        },
        |sum, word| {
            let in_fields = fields
                .iter()
                .filter_map(|(rank, text)| {
                    let (typos, place) = word_in(word, text)?;
                    (typos == 0 || *rank < UNSHOWN).then_some((typos, place, *rank))
                })
                .min();
            let in_variables = names_a_variable(word, task).then_some((0, 0, UNSHOWN));
            let typed: String = word.iter().collect();
            let in_kept = kept
                .and_then(|kept| kept.place(&typed))
                .map(|place| (0, place, KEPT));
            let (typos, place, field) = in_fields
                .into_iter()
                .chain(in_variables)
                .chain(in_kept)
                .min()?;
            Some(Closeness {
                typos: sum.typos + typos,
                partly,
                place: sum.place + place,
                field: sum.field + field,
            })
        },
    );
    // One typo in the line as a whole, for one in a word too short to have any
    // of its own, such as `run ct` for `run cat`.
    by_words.or_else(|| {
        // Not with a number or a date among the words: see `allowed_in`.
        if words.len() < 2 || phrase.len() < 5 || !words.iter().all(|word| has_letter(word)) {
            return None;
        }
        let (typos, field) = fields
            .iter()
            .filter(|(rank, _)| *rank < UNSHOWN)
            .map(|(rank, text)| (edits(phrase, text, true), *rank))
            .min()?;
        (typos <= 1).then_some(Closeness {
            typos,
            partly,
            place: 2,
            field,
        })
    })
}

/// How many typos a word of so many letters may have. More in a short word
/// would find almost anything.
fn allowed(letters: usize) -> usize {
    match letters {
        0..=2 => 0,
        3..=8 => 1,
        _ => 2,
    }
}

fn has_letter(word: &[char]) -> bool {
    word.iter().any(|c| c.is_alphabetic())
}

/// The typos `word` may have. None in a number, a date or a time: one wrong
/// digit is another one.
fn allowed_in(word: &[char]) -> usize {
    if has_letter(word) {
        allowed(word.len())
    } else {
        0
    }
}

/// The typos it takes to find `word` in `text`, and where it then is, as in
/// `Closeness::place`. A word of up to four letters with a typo has to be a whole
/// word of the text, or it would be found inside most lines.
fn word_in(word: &[char], text: &[char]) -> Option<(usize, usize)> {
    let in_word = |at: usize| text.get(at).is_some_and(|c| c.is_alphanumeric());
    let exact = text
        .windows(word.len())
        .enumerate()
        .filter(|(_, part)| *part == word)
        .map(|(at, _)| {
            if at > 0 && in_word(at - 1) {
                2
            } else {
                usize::from(in_word(at + word.len()))
            }
        })
        .min();
    if let Some(place) = exact {
        return Some((0, place));
    }
    let allowed = allowed_in(word);
    if allowed == 0 {
        return None;
    }
    let whole = text
        .split(|c| !c.is_alphanumeric())
        .filter(|other| !other.is_empty())
        .map(|other| edits(word, other, false))
        .min()
        .map(|typos| (typos, 0));
    let inside = (word.len() > 4).then(|| (edits(word, text, true), 2));
    whole
        .into_iter()
        .chain(inside)
        .min()
        .filter(|(typos, _)| *typos <= allowed)
}

/// The edits that turn `word` into `text`, or with `anywhere` into the closest
/// part of it. One letter left out, added or wrong is an edit, and so are two
/// that have changed places.
fn edits(word: &[char], text: &[char], anywhere: bool) -> usize {
    // The distances of each start of `word` to the text up to one letter, for
    // the two letters before the one at hand.
    let mut before = vec![0; word.len() + 1];
    let mut last: Vec<usize> = (0..=word.len()).collect();
    let mut closest = word.len();
    for (j, &letter) in text.iter().enumerate() {
        let mut next = Vec::with_capacity(word.len() + 1);
        next.push(if anywhere { 0 } else { j + 1 });
        for (i, &wanted) in word.iter().enumerate() {
            let mut least = (last[i] + usize::from(wanted != letter))
                .min(last[i + 1] + 1)
                .min(next[i] + 1);
            if i > 0 && j > 0 && wanted == text[j - 1] && word[i - 1] == letter {
                least = least.min(before[i - 1] + 1);
            }
            next.push(least);
        }
        closest = closest.min(next[word.len()]);
        before = std::mem::replace(&mut last, next);
    }
    if anywhere { closest } else { last[word.len()] }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HIDDEN, OwnEstimates, Resource, ScriptEstimate, Spec, State};

    fn task(id: u64, name: &str, command: &str) -> Task {
        Task::new(
            id,
            Spec {
                name: (!name.is_empty()).then(|| name.into()),
                command: command.split(' ').map(String::from).collect(),
                cwd: "/home/me/app".into(),
                ..Spec::default()
            },
        )
    }

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    fn find(query: &str, tasks: &[Task]) -> Vec<u64> {
        super::find(query, tasks, |_| None)
    }

    #[test]
    fn edits_are_counted() {
        for (word, text, whole, part) in [
            ("build", "build", 0, 0),
            ("biuld", "build", 1, 1),
            ("buld", "build", 1, 1),
            ("buiild", "build", 1, 1),
            ("bwild", "build", 1, 1),
            ("ab", "ba", 1, 1),
            ("abc", "cab", 2, 1),
            ("abc", "", 3, 3),
            ("", "abc", 3, 0),
            ("relese", "cargo build --release", 15, 1),
            ("xyz", "abc", 3, 3),
        ] {
            let (word, text) = (chars(word), chars(text));
            assert_eq!(edits(&word, &text, false), whole, "{word:?} {text:?}");
            assert_eq!(edits(&word, &text, true), part, "{word:?} in {text:?}");
        }
    }

    #[test]
    fn longer_words_may_have_more_typos() {
        let got: Vec<usize> = [1, 2, 3, 8, 9, 20].into_iter().map(allowed).collect();
        assert_eq!(got, [0, 0, 1, 1, 2, 2]);
    }

    #[test]
    fn a_word_is_found_whole_at_a_start_or_inside() {
        let found = |word: &str, text: &str| word_in(&chars(word), &chars(text));
        assert_eq!(found("lib", "a lib"), Some((0, 0)));
        assert_eq!(found("lib", "lib.rs"), Some((0, 0)));
        assert_eq!(found("lib", "a libs"), Some((0, 1)));
        assert_eq!(found("lib", "zlib"), Some((0, 2)));
        // The best of the places it is in.
        assert_eq!(found("lib", "zlib lib"), Some((0, 0)));
        assert_eq!(found("lib", ""), None);
        // Up to two letters have to be right.
        assert_eq!(found("lb", "lab"), None);
        // Three or four: one typo, against a whole word.
        assert_eq!(found("lbs", "the libs"), Some((1, 0)));
        assert_eq!(found("libz", "libs"), Some((1, 0)));
        assert_eq!(found("lbs", "zlibsz"), None);
        assert_eq!(found("libz", "zlibsz"), None);
        // Longer: also inside a word.
        assert_eq!(found("relese", "cargo --release"), Some((1, 0)));
        assert_eq!(found("relese", "prereleased"), Some((1, 2)));
        assert_eq!(found("rlese", "release"), None);
        assert_eq!(found("instalation", "installation"), Some((1, 0)));
        assert_eq!(found("instalaton", "installation"), Some((2, 0)));
        assert_eq!(found("instltn", "installation"), None);
    }

    #[test]
    fn the_examples_of_what_is_wanted_are_found() {
        let tasks = [task(1, "build libs", "make"), task(2, "", "cargo test")];
        assert_eq!(find("biuld libs", &tasks), [1]);
        let release = [task(3, "", "cargo build --release"), task(4, "", "make")];
        assert_eq!(find("relese", &release), [3]);
        assert_eq!(find("deploy", &tasks), [0u64; 0]);
        assert_eq!(find("  ", &tasks), [0u64; 0]);
    }

    #[test]
    fn every_word_has_to_match() {
        let tasks = [task(1, "build libs", "make")];
        assert_eq!(find("LIBS Build", &tasks), [1]);
        assert_eq!(find("build docs", &tasks), [0u64; 0]);
    }

    #[test]
    fn a_typo_in_a_short_word_is_made_up_for_by_the_rest() {
        let tasks = [task(1, "run it", "make")];
        assert_eq!(find("run ot", &tasks), [1]);
        // Also in a line of five letters, and of more than two words.
        assert_eq!(find("un ot", &tasks), [1]);
        assert_eq!(find("run ot make", &[task(2, "", "run it make")]), [2]);
        // Not two of them, not in a single word and not in a very short line.
        assert_eq!(find("ran ot", &tasks), [0u64; 0]);
        assert_eq!(find("ot", &tasks), [0u64; 0]);
        assert_eq!(find("n ot", &tasks), [0u64; 0]);
    }

    #[test]
    fn the_folder_branch_and_worktree_are_searched() {
        let mut one = task(1, "", "make");
        one.spec.branch = Some("fix-login".into());
        let mut two = task(2, "", "make");
        two.spec.worktree = Some("/trees/payments".into());
        let mut three = task(3, "", "make");
        three.spec.cwd = "/home/me/website".into();
        let tasks = [one, two, three];
        assert_eq!(find("login", &tasks), [1]);
        assert_eq!(find("payments", &tasks), [2]);
        assert_eq!(find("website", &tasks), [3]);
    }

    /// A task with something of its own in every place a search looks.
    fn full() -> Task {
        let pairs = |list: &[(&str, &str)]| {
            (list.iter())
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect()
        };
        let mut task = task(7, "nightly", "make all");
        task.spec.branch = Some("topic".into());
        task.spec.worktree = Some("/trees/quartz".into());
        task.spec.needs = vec![Resource::Gpu];
        task.spec.priority = Priority::Low;
        task.spec.key = "kestrel".into();
        task.spec.estimate_secs = Some(61);
        task.spec.estimator_shell = Some("ask-oracle".into());
        task.spec.rtq_command = Some("rtq submit --retain".into());
        task.spec.rtq_options = Some(vec![("--colour".into(), "mauve".into())]);
        task.spec.after = Some(3);
        task.spec.resubmit_of = Some(4);
        task.spec.set_env = pairs(&[("FLAVOUR", "umami"), ("HUSH", HIDDEN)]);
        task.spec.prepended = vec![("LIB".into(), "/opt/zephyr".into())];
        task.spec.changed_secrets = Some(vec!["WHISPER".into()]);
        task.spec.env_names = vec!["CARGO_HOME".into()];
        task.state = State::Failed;
        task.exit_code = Some(93);
        task.note = Some("ran out of walnuts".into());
        task.added_at = Some("2001-02-03 04:05:06".into());
        task.started_at = Some("2011-12-13 14:15:16".into());
        task.finished_at = Some("2021-10-22 23:24:25".into());
        task.submitted_ms = 0;
        task.started_ms = Some(422_000);
        task.finished_ms = Some(1_159_000);
        task.own_estimates = Some(OwnEstimates {
            history_secs: Some(121),
            estimator_secs: Some(181),
            scripts_secs: Some(241),
            scripts_at_least_secs: Some(301),
        });
        task.script_estimates = vec![ScriptEstimate {
            path: "lint.ps1".into(),
            ms: 54_000,
            complete: true,
        }];
        task
    }

    #[test]
    fn all_that_a_task_says_about_itself_is_searched() {
        let tasks = [full()];
        for typed in [
            "7",
            "#7",
            "nightly",
            "make all",
            "topic",
            "quartz",
            "failed",
            "gpu",
            "low",
            "kestrel",
            "1m 01s",
            "ask-oracle",
            "--retain",
            "mauve",
            "--colour",
            "#3",
            "#4",
            "umami",
            "flavour=umami",
            "HUSH",
            "zephyr",
            "LIB",
            "whisper",
            "cargo_home",
            "93",
            "exit",
            "walnuts",
            "2001-02-03",
            "02-03",
            "04:05",
            "2011-12",
            "14:15:16",
            "2021-10-22 23:24:25",
            // Waited and ran.
            "7m 02s",
            "12m 17s",
            "2m 01s",
            "3m 01s",
            "4m 01s",
            "5m 01s",
            "lint.ps1",
            "54s",
        ] {
            assert_eq!(find(typed, &tasks), [7], "{typed}");
        }
    }

    #[test]
    fn how_long_is_searched_only_once_a_task_has_ended() {
        let mut task = full();
        task.state = State::Running;
        for typed in ["7m 02s", "12m 17s"] {
            assert_eq!(find(typed, std::slice::from_ref(&task)), [0u64; 0]);
        }
        // One that never started waited until it ended.
        task.state = State::Cancelled;
        task.started_ms = None;
        assert_eq!(find("19m 19s", &[task]), [7]);
    }

    #[test]
    fn a_typo_is_made_up_for_only_in_what_the_queue_view_shows() {
        let tasks = [full()];
        // Each has a letter wrong.
        for shown in [
            "nightlx",
            "topix",
            "quartx",
            "faileb",
            "walnutz",
            "priorite",
            "ran out of walnutz",
        ] {
            assert_eq!(find(shown, &tasks), [7], "{shown}");
        }
        for unshown in [
            "kestrex",
            "umamj",
            "mauvf",
            "zephyx",
            "whispex",
            "ask-oraclf",
            "lint.pz1",
            "flavour=umamj",
            "--retain mauvf",
            // Also not as one typo in the line as a whole.
            "rtq submix",
        ] {
            assert_eq!(find(unshown, &tasks), [0u64; 0], "{unshown}");
        }
    }

    #[test]
    fn a_number_or_a_time_has_to_be_right() {
        let tasks = [full()];
        // Each is one digit off, alone and among other words.
        // The finish is shown in the queue view, where a word could have a typo.
        for typed in [
            "94",
            "2001-02-04",
            "2021-10-23",
            "04:06",
            "kestrel 94",
            "make 94",
        ] {
            assert_eq!(find(typed, &tasks), [0u64; 0], "{typed}");
        }
        // With a letter it is a word, and may have a typo.
        assert_eq!(find("make9", &tasks), [7]);
    }

    #[test]
    fn the_task_of_a_number_comes_before_those_that_only_hold_it() {
        let mut waits = task(20, "12 things", "make");
        waits.spec.after = Some(12);
        let tasks = [task(12, "", "make"), waits, task(120, "", "make")];
        assert_eq!(find("12", &tasks), [12, 20, 120]);
        assert_eq!(find("#12", &tasks), [12, 20, 120]);
    }

    #[test]
    fn a_variable_a_task_was_only_given_is_found_by_its_whole_name() {
        let mut waiting = task(1, "", "make");
        waiting.spec.env = Some([("CARGO_HOME".into(), "/opt/inherited".into())].into());
        let tasks = [waiting];
        assert_eq!(find("Cargo_Home", &tasks), [1]);
        for typed in ["cargo", "cargo_hom", "inherited"] {
            assert_eq!(find(typed, &tasks), [0u64; 0], "{typed}");
        }
        // Also once only its names are left.
        let mut ended = tasks[0].clone();
        ended.spec.forget_env();
        assert_eq!(find("cargo_home", &[ended]), [1]);
    }

    #[test]
    fn what_is_kept_of_a_task_is_searched_as_typed() {
        let tasks = [task(1, "", "make"), task(2, "", "make")];
        let kept = Kept::new(["echo Zanzibar\n".to_string(), "other".to_string()]);
        let found = |typed: &str| super::find(typed, &tasks, |id| (id == 1).then_some(&kept));
        assert_eq!(found("zanzibar"), [1]);
        assert_eq!(found("ZANZ make"), [1]);
        assert_eq!(found("zanzibr"), [0u64; 0]);
        // In the line of a task itself it comes first.
        assert_eq!(found("make"), [2, 1]);
        let named = [task(1, "", "make"), task(2, "zanzibar", "make")];
        let found = super::find("zanzibar", &named, |id| (id == 1).then_some(&kept));
        assert_eq!(found, [2, 1]);
    }

    #[test]
    fn a_word_is_placed_in_what_is_kept() {
        let place = |text: &str| Kept::new([text.to_string()]).place("lib");
        assert_eq!(place("a lib"), Some(0));
        assert_eq!(place("lib.rs"), Some(0));
        assert_eq!(place("a libs"), Some(1));
        assert_eq!(place("zlib"), Some(2));
        assert_eq!(place("zlib libs lib"), Some(0));
        assert_eq!(place("zlib libs"), Some(1));
        assert_eq!(place("labs"), None);
        let both = Kept::new(["zlib".to_string(), "a libs".to_string()]);
        assert_eq!(both.place("lib"), Some(1));
    }

    #[test]
    fn the_closest_come_first() {
        // Each is closer than the next in one way only, and older, so that the
        // order is not that of the ids.
        let mut branch = task(5, "", "make");
        branch.spec.branch = Some("test".into());
        let mut folder = task(6, "", "make");
        folder.spec.cwd = "/test".into();
        let tasks = [
            task(1, "test", "make"),
            task(2, "test all", "make"),
            task(3, "", "make test"),
            branch,
            folder,
            task(7, "testing", "make"),
            task(8, "contest", "make"),
            task(9, "tset", "make"),
        ];
        assert_eq!(find("test", &tasks), [1, 2, 3, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn a_command_typed_in_full_comes_before_a_longer_one() {
        let tasks = [task(1, "", "make all"), task(2, "", "make all docs")];
        assert_eq!(find("make all", &tasks), [1, 2]);
    }

    #[test]
    fn equally_close_tasks_come_newest_first() {
        let tasks = [task(1, "lint", "make"), task(2, "lint", "make")];
        assert_eq!(find("lint", &tasks), [2, 1]);
    }

    #[test]
    fn only_the_start_of_a_very_long_search_is_read() {
        let tasks = [task(1, "lint", "make")];
        let long = format!("lint{}zzzzzz", " ".repeat(LONGEST_QUERY));
        assert_eq!(find(&long, &tasks), [1]);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;
    use crate::model::{Spec, date_text};

    fn find(query: &str, tasks: &[Task]) -> Vec<u64> {
        super::find(query, tasks, |_| None)
    }

    fn task(id: u64, name: &str) -> Task {
        Task::new(
            id,
            Spec {
                name: Some(name.into()),
                command: vec!["make".into()],
                ..Spec::default()
            },
        )
    }

    /// A name of one to four words, long enough that one typo leaves enough of it.
    fn name() -> impl Strategy<Value = String> {
        prop::collection::vec("[a-z]{3,10}", 1..5)
            .prop_map(|words| words.join(" "))
            .prop_filter("too short", |name| name.len() >= 4)
    }

    /// A letter left out, added or wrong, or two that have changed places.
    fn typo(name: &str, kind: u8, at: prop::sample::Index, letter: char) -> String {
        let mut chars: Vec<char> = name.chars().collect();
        let at = at.index(chars.len());
        match kind {
            0 => {
                chars.remove(at);
            }
            1 => chars.insert(at, letter),
            2 => chars[at] = letter,
            _ => {
                let first = at.min(chars.len() - 2);
                chars.swap(first, first + 1);
            }
        }
        chars.into_iter().collect()
    }

    proptest! {
        #[test]
        fn one_typo_still_finds_the_task(
            names in prop::collection::vec(name(), 1..6),
            which in any::<prop::sample::Index>(),
            kind in 0..4u8,
            at in any::<prop::sample::Index>(),
            letter in prop::char::range('a', 'z'),
        ) {
            let tasks: Vec<Task> =
                (1..).zip(&names).map(|(id, name)| task(id, name)).collect();
            let which = which.index(tasks.len());
            let typed = typo(&names[which], kind, at, letter);
            prop_assert!(find(&typed, &tasks).contains(&tasks[which].id), "{typed}");
        }

        /// However many others have the words in them too.
        #[test]
        fn a_task_searched_by_its_name_comes_first(
            name in name(),
            others in prop::collection::vec("[a-z]{1,6}", 0..6),
        ) {
            let mut tasks = vec![task(1, &name)];
            for (id, more) in (2..).zip(&others) {
                tasks.push(task(id, &format!("{name} {more}")));
            }
            prop_assert_eq!(find(&name, &tasks).first().copied(), Some(1));
        }

        #[test]
        fn what_shares_no_letter_finds_nothing(
            names in prop::collection::vec("[a-m]{1,10}( [a-m]{1,10}){0,3}", 1..6),
            // Letters that no word of rtq's own has, such as a state.
            typed in "[α-ω]{1,12}( [α-ω]{1,12}){0,3}",
        ) {
            let tasks: Vec<Task> =
                (1..).zip(&names).map(|(id, name)| task(id, name)).collect();
            prop_assert_eq!(find(&typed, &tasks), Vec::<u64>::new());
        }

        #[test]
        fn any_text_is_searched_for(
            typed in crate::testing::text(&[" ", "a", "é", "İ", "-", "build"]),
            name in crate::testing::text(&[" ", "a", "é", "İ", "-", "build"]),
        ) {
            let tasks = [task(1, &name)];
            prop_assert!(find(&typed, &tasks).len() <= 1);
        }

        #[test]
        fn a_task_is_found_by_its_number_and_any_part_of_its_time(
            id in 1u64..100_000,
            ms in 0u64..4_000_000_000_000,
            from in prop::sample::select(vec![0usize, 5, 8, 11, 14]),
            to in prop::sample::select(vec![4usize, 7, 10, 13, 16, 19]),
        ) {
            let mut task = task(id, "x");
            task.added_at = Some(date_text(ms));
            let tasks = [task];
            prop_assert_eq!(find(&id.to_string(), &tasks), [id]);
            if from < to {
                let typed = &date_text(ms)[from..to];
                prop_assert_eq!(find(typed, &tasks), [id], "{}", typed);
            }
        }

        #[test]
        fn a_typo_finds_what_is_shown_and_not_what_is_not(
            text in "[α-ω]{9,20}",
            at in any::<prop::sample::Index>(),
        ) {
            let mut typed: Vec<char> = text.chars().collect();
            let at = at.index(typed.len());
            typed[at] = 'ж';
            let typed: String = typed.into_iter().collect();
            let mut shown = task(1, "x");
            shown.note = Some(text.clone());
            let mut unshown = task(2, "y");
            unshown.spec.set_env.insert("GREEK".into(), text);
            prop_assert_eq!(find(&typed, &[shown, unshown]), [1], "{}", typed);
        }

        /// A value set for a task is found, and what is kept of one too.
        #[test]
        fn a_part_of_a_value_or_of_what_is_kept_finds_the_task(
            value in "[α-ω]{4,20}",
            text in "[ а-я\n]{0,20}[α-ω]{4,20}[ а-я\n]{0,20}",
            at in any::<prop::sample::Index>(),
        ) {
            let mut one = task(1, "x");
            one.spec.set_env.insert("GREEK".into(), value.clone());
            let kept = Kept::new([text.clone()]);
            let tasks = [one, task(2, "y")];
            for whole in [value, text] {
                let word: Vec<&str> = whole.split_whitespace().collect();
                let word: Vec<char> = word[at.index(word.len())].chars().collect();
                let part: String = word[at.index(word.len())..].iter().collect();
                let found = super::find(&part, &tasks, |id| (id == 1).then_some(&kept));
                prop_assert_eq!(found, [1], "{}", part);
            }
        }

        /// The whole-text distance is that of two texts, whichever is first, and
        /// the closest part is never further off than the whole.
        #[test]
        fn edits_behave_as_a_distance(a in "[abc]{0,10}", b in "[abc]{0,10}") {
            let a: Vec<char> = a.chars().collect();
            let b: Vec<char> = b.chars().collect();
            let whole = edits(&a, &b, false);
            prop_assert_eq!(whole, edits(&b, &a, false));
            prop_assert_eq!(whole == 0, a == b);
            prop_assert!(whole <= a.len().max(b.len()));
            prop_assert!(whole >= a.len().abs_diff(b.len()));
            prop_assert!(edits(&a, &b, true) <= whole);
        }
    }
}
