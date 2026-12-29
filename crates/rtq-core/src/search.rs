//! Finding tasks by words that may be misspelled or cut short. No side effects.
//!
//! Written here because the common fuzzy matchers only allow letters to be left
//! out, so they would not find `build` by `biuld`.

use std::cmp::Reverse;

use crate::model::Task;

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
    /// 0 for each word found in the name, then command, branch and folder.
    field: usize,
}

/// The tasks that match `query`, the closest first and among equals the newest.
/// Every word of it has to be in the name, command, branch or folder of a task,
/// in any case of letters and with a few typos in longer words.
pub fn find<'a>(query: &str, tasks: impl IntoIterator<Item = &'a Task>) -> Vec<u64> {
    let query: String = query.chars().take(LONGEST_QUERY).collect();
    let words: Vec<Vec<char>> = query.split_whitespace().map(lower).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let phrase = words.join(&' ');
    let mut found: Vec<(Closeness, Reverse<u64>)> = tasks
        .into_iter()
        .filter_map(|task| Some((closeness(&words, &phrase, task)?, Reverse(task.id))))
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, Reverse(id))| id).collect()
}

fn lower(text: &str) -> Vec<char> {
    text.chars().flat_map(char::to_lowercase).collect()
}

fn closeness(words: &[Vec<char>], phrase: &[char], task: &Task) -> Option<Closeness> {
    let spec = &task.spec;
    let command = spec.command_line();
    let fields: Vec<(usize, Vec<char>)> = [
        (0, spec.name.as_deref()),
        (1, Some(command.as_str())),
        (2, spec.branch.as_deref()),
        (3, spec.worktree.as_deref()),
        (3, Some(spec.cwd.as_str())),
    ]
    .into_iter()
    .filter_map(|(rank, text)| Some((rank, lower(text?))))
    .collect();
    let partly = fields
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
            let (typos, place, field) = fields
                .iter()
                .filter_map(|(rank, text)| {
                    let (typos, place) = word_in(word, text)?;
                    Some((typos, place, *rank))
                })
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
        if words.len() < 2 || phrase.len() < 5 {
            return None;
        }
        let (typos, field) = fields
            .iter()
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
    let allowed = allowed(word.len());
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
    use crate::model::Spec;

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
    use crate::model::Spec;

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
            typed in "[n-qs-tv-z]{1,12}( [n-qs-tv-z]{1,12}){0,3}",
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
