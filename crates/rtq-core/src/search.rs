//! Finding tasks by words that may be misspelled or cut short, or by a regular
//! expression. No side effects.
//!
//! The words are matched here because the common fuzzy matchers only allow
//! letters to be left out, so they would not find `build` by `biuld`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use regex::{Regex, RegexBuilder};

use crate::model::{Asked, Priority, Task, format_secs};

/// What is typed past this many characters is not searched for.
const LONGEST_QUERY: usize = 200;

/// The most matches of an expression that are counted in one text. Each one is
/// another search, which a long text could make very many of.
const MATCHES_COUNTED: usize = 100;

/// What to search for: the words that were typed, or one regular expression.
#[derive(Debug)]
pub struct Query(Read);

#[derive(Debug)]
enum Read {
    Words(String),
    /// Nothing typed, which an expression would find everywhere.
    Nothing,
    Expression(Box<Expression>),
}

#[derive(Debug)]
struct Expression {
    anywhere: Regex,
    /// Only for all of a text. `None` when what was typed cannot be held
    /// between two others, such as when it ends in a comment of `(?x)`.
    whole: Option<Regex>,
}

impl Query {
    /// What the background process needs to build the same query.
    pub(crate) fn input(&self) -> (&str, bool) {
        match &self.0 {
            Read::Words(typed) => (typed, false),
            Read::Nothing => ("", true),
            Read::Expression(expression) => (expression.anywhere.as_str(), true),
        }
    }

    /// Reads what was typed. The error says why it is no regular expression, in
    /// a few lines that point at the place.
    pub fn new(typed: &str, regex: bool) -> Result<Query, String> {
        if !regex {
            return Ok(Query(Read::Words(typed.into())));
        }
        if typed.is_empty() {
            return Ok(Query(Read::Nothing));
        }
        // Cutting it off, as is done with words, would change what it means.
        if typed.chars().count() > LONGEST_QUERY {
            return Err(format!(
                "a regular expression can have at most {LONGEST_QUERY} characters"
            ));
        }
        // Lines of a script or an env file, which on Windows end in `\r\n`.
        let build = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .multi_line(true)
                .crlf(true)
                .build()
        };
        let anywhere = build(typed).map_err(|error| error.to_string())?;
        let whole = build(&format!("\\A(?:{typed})\\z")).ok();
        Ok(Query(Read::Expression(Box::new(Expression {
            anywhere,
            whole,
        }))))
    }
}

/// How many places in a task have what was typed. The task with more comes
/// first, and the counts matter in the order they are written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Matches {
    /// Without a typo, in what the queue view shows.
    shown_exact: usize,
    shown: usize,
    /// The same in all of the task.
    exact: usize,
    all: usize,
}

impl Matches {
    /// Adds what one thing about a task has.
    fn add(&mut self, shown: bool, exact: usize, all: usize) {
        if shown {
            self.shown_exact += exact;
            self.shown += all;
        }
        self.exact += exact;
        self.all += all;
    }
}

/// One thing that a task says about itself.
struct Field<T = String> {
    text: T,
    /// The queue view shows it.
    shown: bool,
    /// A typo in a word is made up for.
    typos: bool,
}

/// A word, or the text of a pair of quotes, that a task has to have.
#[derive(Debug, PartialEq)]
struct Term {
    word: Vec<char>,
    /// In quotes, so it has to be there as typed.
    quoted: bool,
}

/// What is asked of a task on one side of a `+`.
#[derive(Debug, Default, PartialEq)]
struct Group {
    wanted: Vec<Term>,
    unwanted: Vec<Vec<char>>,
}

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

    /// How many places have the word.
    fn count(&self, word: &str) -> usize {
        self.0
            .iter()
            .map(|text| text.match_indices(word).count())
            .sum()
    }

    fn has(&self, word: &str) -> bool {
        self.0.iter().any(|text| text.contains(word))
    }

    /// How many places an expression matches.
    fn count_of(&self, expression: &Regex) -> usize {
        self.0.iter().map(|text| count_of(expression, text)).sum()
    }
}

/// How many places in `text` `expression` matches. A match of no text, such as
/// of `^`, is at every place and says nothing, but still finds the task.
fn count_of(expression: &Regex, text: &str) -> usize {
    let mut found = expression.find_iter(text).take(MATCHES_COUNTED).peekable();
    if found.peek().is_none() {
        return 0;
    }
    found.filter(|found| !found.is_empty()).count().max(1)
}

/// The tasks that match `query`, those with the most matches first, as
/// `Matches` counts them, and among equals the newest. `kept` gives what is kept of a task apart from the task itself. An expression
/// is looked for in one such thing at a time, in any case of letters.
pub fn matching<'a, 'k>(
    query: &Query,
    tasks: impl IntoIterator<Item = &'a Task>,
    kept: impl Fn(u64) -> Option<&'k Kept>,
) -> Vec<u64> {
    match &query.0 {
        Read::Words(typed) => find(typed, tasks, kept),
        Read::Nothing => Vec::new(),
        Read::Expression(expression) => {
            ranked(tasks, |task| matched(expression, task, kept(task.id)))
        }
    }
}

/// The tasks that have matches counted, the most first.
fn ranked<'a>(
    tasks: impl IntoIterator<Item = &'a Task>,
    matches: impl Fn(&Task) -> Option<Matches>,
) -> Vec<u64> {
    let mut found: Vec<(Reverse<Matches>, Reverse<u64>)> = tasks
        .into_iter()
        .filter_map(|task| Some((Reverse(matches(task)?), Reverse(task.id))))
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, Reverse(id))| id).collect()
}

/// What the task has of an expression, if it matches it.
fn matched(expression: &Expression, task: &Task, kept: Option<&Kept>) -> Option<Matches> {
    let anywhere = &expression.anywhere;
    let whole = |text: &str| {
        let whole = expression.whole.as_ref();
        whole.is_some_and(|whole| whole.is_match(text))
    };
    let mut fields = fields(task);
    // Also without its `#`, so that `^12$` finds the task, but not to count the
    // number twice.
    if !anywhere.is_match(&format!("#{}", task.id)) {
        fields.push(Field {
            text: task.id.to_string(),
            shown: true,
            typos: true,
        });
    }
    let mut matches = Matches::default();
    for field in &fields {
        let found = count_of(anywhere, &field.text);
        matches.add(field.shown, found, found);
    }
    // As with words, the name of an inherited variable only as a whole.
    let named = variables(task)
        .filter(|name| whole(name) && !written(name, task))
        .count();
    let in_kept = kept.map_or(0, |kept| kept.count_of(anywhere));
    matches.add(false, named + in_kept, named + in_kept);
    (matches.all > 0 || variables(task).any(|name| whole(name))).then_some(matches)
}

/// The tasks that have the words of `query`, those with the most matches first
/// and among equals the newest. A space between words is "and", `+` is "or", `-` before a word leaves out the
/// tasks that have it, and text in quotes is one word. A word has to be in
/// something known about a task, in any case of letters. In what the queue view
/// shows of one, longer words that are not quoted may have a few typos. `kept`
/// gives what is kept of a task apart from the task itself.
pub fn find<'a, 'k>(
    query: &str,
    tasks: impl IntoIterator<Item = &'a Task>,
    kept: impl Fn(u64) -> Option<&'k Kept>,
) -> Vec<u64> {
    let query: String = query.chars().take(LONGEST_QUERY).collect();
    let groups = parse(&query);
    if groups.is_empty() {
        return Vec::new();
    }
    // Each word once, however often it was typed, with a typo made up for
    // unless it is only ever in quotes.
    let mut words: BTreeMap<&[char], bool> = BTreeMap::new();
    for term in groups.iter().flat_map(|group| &group.wanted) {
        *words.entry(&term.word).or_default() |= !term.quoted;
    }
    ranked(tasks, |task| {
        let fields: Vec<Field<Vec<char>>> = fields(task)
            .into_iter()
            .map(|field| Field {
                text: lower(&field.text),
                shown: field.shown,
                typos: field.typos,
            })
            .collect();
        let kept = kept(task.id);
        let mut matches = Matches::default();
        let found: BTreeMap<&[char], Matches> = words
            .iter()
            .map(|(&word, &typos)| {
                let found = matches_of(word, typos, task, &fields, kept);
                matches.shown_exact += found.shown_exact;
                matches.shown += found.shown;
                matches.exact += found.exact;
                matches.all += found.all;
                (word, found)
            })
            .collect();
        let allowed = |group: &&Group| {
            let left_out = |word: &Vec<char>| has(word, task, &fields, kept);
            !group.unwanted.iter().any(left_out)
        };
        let has_term = |term: &Term| {
            let found = found.get(&term.word[..]).copied().unwrap_or_default();
            let found = if term.quoted { found.exact } else { found.all };
            found > 0 || names_a_variable(&term.word, task)
        };
        // With `+`, one side that matches is enough.
        let mut sides = groups.iter().filter(allowed);
        if sides.any(|group| group.wanted.iter().all(has_term)) {
            return Some(matches);
        }
        let mut sides = groups.iter().filter(allowed);
        sides.any(|group| one_typo_in_all(group, &fields)).then(|| {
            // What was typed is shown, though not as typed.
            matches.shown = matches.shown.max(1);
            matches.all = matches.all.max(1);
            matches
        })
    })
}

fn lower(text: &str) -> Vec<char> {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// The sides of the `+`s of what was typed, without those that ask for nothing,
/// such as what follows a `+` that is the last thing typed so far.
fn parse(query: &str) -> Vec<Group> {
    let mut groups = vec![Group::default()];
    let mut letters = query.chars().peekable();
    let in_word = |c: &char| !c.is_whitespace() && *c != '+' && *c != '"';
    // Each turn takes a letter here, so that the loop ends whatever it then does.
    while let Some(first) = letters.next() {
        if first == '+' {
            groups.push(Group::default());
            continue;
        }
        if first.is_whitespace() {
            continue;
        }
        let not = first == '-';
        let first = if not {
            letters.next_if(|c| *c == '"' || in_word(c))
        } else {
            Some(first)
        };
        let quoted = first == Some('"');
        let mut word = String::new();
        if quoted {
            // One that is not closed, as while it is typed, goes to the end.
            word.extend(letters.by_ref().take_while(|&c| c != '"'));
        } else {
            word.extend(first);
            while let Some(c) = letters.next_if(in_word) {
                word.push(c);
            }
        }
        // A `-` or a pair of quotes with nothing to it asks for nothing.
        if word.is_empty() {
            continue;
        }
        let word = lower(&word);
        if let Some(group) = groups.last_mut() {
            if not {
                group.unwanted.push(word);
            } else {
                group.wanted.push(Term { word, quoted });
            }
        }
    }
    groups.retain(|group| *group != Group::default());
    groups
}

/// Everything a task says about itself. No value of a variable that the task
/// only inherited is here: it was not set for the task, may be secret and is
/// gone once the task has finished.
fn fields(task: &Task) -> Vec<Field> {
    let spec = &task.spec;
    let mut shown = vec![
        format!("#{}", task.id),
        spec.command_line(),
        task.state().label().into(),
    ];
    shown.extend(spec.name.clone());
    shown.extend(spec.branch.clone());
    shown.extend(spec.worktree.clone());

    shown.extend(task.exit_code().map(|code| format!("exit {code}")));
    shown.extend(task.note().map(str::to_string));
    shown.extend(spec.needs.iter().map(|need| need.label().into()));
    shown.extend(task.finished_text());
    let mut rest = vec![task.added_text(), spec.key.clone()];
    match spec.priority {
        // Only a low priority is shown.
        Priority::Low => shown.push("low priority".into()),
        Priority::Normal => rest.push("normal".into()),
    }
    rest.extend(task.started_text());
    // Those of a task that has yet to end change from one moment to the next.
    if task.state().is_finished() {
        let waited_until = task.started_ms().or(task.finished_ms());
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

    let field = |shown, typos| move |text| Field { text, shown, typos };
    let mut fields: Vec<Field> = shown.into_iter().map(field(true, true)).collect();
    // The queue view shows the folder only of a task that has no worktree.
    fields.push(field(spec.worktree.is_none(), true)(spec.cwd.clone()));
    fields.extend(rest.into_iter().map(field(false, false)));
    fields
}

/// The names of the variables that the task was given.
fn variables(task: &Task) -> impl Iterator<Item = &String> {
    task.env()
        .into_iter()
        .flat_map(|env| env.keys())
        .chain(task.env_names())
}

/// Whether `word` is the whole name of a variable the task was given. Only as a
/// whole: nearly every task has the same inherited ones, such as `CARGO_HOME`,
/// which would otherwise be found by every `cargo`.
fn names_a_variable(word: &[char], task: &Task) -> bool {
    variables(task).any(|name| lower(name) == word)
}

/// Whether the variable `name` is among the fields too, with its value.
fn written(name: &str, task: &Task) -> bool {
    let spec = &task.spec;
    spec.set_env.contains_key(name) || spec.prepended.iter().any(|(set, _)| set == name)
}

/// Whether the task has `word` as typed, anywhere that is searched.
fn has(word: &[char], task: &Task, fields: &[Field<Vec<char>>], kept: Option<&Kept>) -> bool {
    let typed: String = word.iter().collect();
    fields
        .iter()
        .any(|field| occurrences(word, &field.text) > 0)
        || names_a_variable(word, task)
        || kept.is_some_and(|kept| kept.has(&typed))
}

/// The places in the task that have `word`, with `typos` also misspelled.
fn matches_of(
    word: &[char],
    typos: bool,
    task: &Task,
    fields: &[Field<Vec<char>>],
    kept: Option<&Kept>,
) -> Matches {
    let mut matches = Matches::default();
    for field in fields {
        let exact = occurrences(word, &field.text);
        let all = if typos && field.typos {
            places(word, &field.text)
        } else {
            exact
        };
        matches.add(field.shown, exact, all);
    }
    let named = variables(task)
        .filter(|name| lower(name) == word && !written(name, task))
        .count();
    let typed: String = word.iter().collect();
    let in_kept = kept.map_or(0, |kept| kept.count(&typed));
    matches.add(false, named + in_kept, named + in_kept);
    matches
}

/// Whether what one side of a `+` wants is there as a whole with one typo, for
/// one in a word too short to have any of its own, such as `run ct` for
/// `run cat`.
fn one_typo_in_all(group: &Group, fields: &[Field<Vec<char>>]) -> bool {
    let words: Vec<&[char]> = group.wanted.iter().map(|term| &term.word[..]).collect();
    let phrase = &words.join(&' ')[..];
    // Not with a number or a date among the words: see `allowed_in`. Nor with
    // quoted text, which has to be right.
    words.len() >= 2
        && phrase.len() >= 5
        && !group.wanted.iter().any(|term| term.quoted)
        && words.iter().all(|word| has_letter(word))
        && fields
            .iter()
            .any(|field| field.typos && edits(phrase, &field.text, true) <= 1)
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

/// How many times `word` is in `text` as typed, none over another.
fn occurrences(word: &[char], text: &[char]) -> usize {
    // With where the next one may start.
    let parts = text.windows(word.len()).enumerate();
    let (found, _) = parts.fold((0, 0), |(found, free), (at, part)| {
        if at >= free && part == word {
            (found + 1, at + word.len())
        } else {
            (found, free)
        }
    });
    found
}

/// How many places in `text` have `word`, as typed or with the typos it may
/// have. A word of up to four letters with a typo has to be a whole word of the
/// text, or it would be found inside most lines.
fn places(word: &[char], text: &[char]) -> usize {
    let allowed = allowed_in(word);
    if allowed == 0 {
        return occurrences(word, text);
    }
    if word.len() > 4 {
        // The place that ends first and then the next after it, which finds the
        // most that do not overlap.
        let (mut found, mut rest) = (0, text);
        while let Some(end) = distances(word, rest, true).position(|typos| typos <= allowed) {
            found += 1;
            rest = &rest[end + 1..];
        }
        return found;
    }
    let misspelled = text
        .split(|c| !c.is_alphanumeric())
        .filter(|other| !other.is_empty() && occurrences(word, other) == 0)
        .filter(|other| edits(word, other, false) <= allowed)
        .count();
    occurrences(word, text) + misspelled
}

/// For each letter of `text`, the edits that turn `word` into the text up to it,
/// or with `anywhere` into the closest part that ends there. One letter left
/// out, added or wrong is an edit, and so are two that have changed places.
fn distances<'a>(
    word: &'a [char],
    text: &'a [char],
    anywhere: bool,
) -> impl Iterator<Item = usize> + 'a {
    // The distances of each start of `word` to the text up to one letter, for
    // the two letters before the one at hand.
    let mut before = vec![0; word.len() + 1];
    let mut last: Vec<usize> = (0..=word.len()).collect();
    let mut next = Vec::with_capacity(word.len() + 1);
    text.iter().enumerate().map(move |(j, &letter)| {
        next.clear();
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
        std::mem::swap(&mut before, &mut last);
        std::mem::swap(&mut last, &mut next);
        last[word.len()]
    })
}

/// The edits that turn `word` into `text`, or with `anywhere` into the closest
/// part of it.
fn edits(word: &[char], text: &[char], anywhere: bool) -> usize {
    let distances = distances(word, text, anywhere);
    if anywhere {
        distances
            .min()
            .map_or(word.len(), |least| least.min(word.len()))
    } else {
        distances.last().unwrap_or(word.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HIDDEN, OwnEstimates, Resource, ScriptEstimate, Spec, State};
    use crate::testing;

    fn task(id: u64, name: &str, command: &str) -> Task {
        let words: Vec<&str> = command.split(' ').collect();
        let spec = Spec {
            name: (!name.is_empty()).then(|| name.into()),
            cwd: "/home/me/app".into(),
            ..testing::spec(&words)
        };
        crate::testing::queued(id, spec)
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
    fn a_word_is_found_in_each_place_that_has_it() {
        let found = |word: &str, text: &str| places(&chars(word), &chars(text));
        assert_eq!(found("lib", "zlib lib libs"), 3);
        assert_eq!(found("lib", ""), 0);
        assert_eq!(found("aa", "aaaaa"), 2);
        // Up to two letters have to be right.
        assert_eq!(found("lb", "lab"), 0);
        // Three or four: one typo, against a whole word.
        assert_eq!(found("lbs", "the libs"), 1);
        assert_eq!(found("libz", "libs zlib libz"), 2);
        assert_eq!(found("lbs", "zlibsz"), 0);
        assert_eq!(found("libz", "zlibsz"), 0);
        // Longer: also inside a word.
        assert_eq!(found("relese", "cargo --release prereleased"), 2);
        assert_eq!(found("release", "release relese releasrelease"), 4);
        assert_eq!(found("rlese", "release"), 0);
        assert_eq!(found("instalation", "installation"), 1);
        assert_eq!(found("instalaton", "installation"), 1);
        assert_eq!(found("instltn", "installation"), 0);
        // No letter is in two places.
        assert_eq!(found("aaaaa", "aaaaaaa"), 1);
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
    fn what_is_typed_is_read_as_sides_of_a_plus() {
        let term = |word: &str, quoted| Term {
            word: chars(word),
            quoted,
        };
        let group = |wanted, unwanted: &[&str]| Group {
            wanted,
            unwanted: unwanted.iter().map(|word| chars(word)).collect(),
        };
        let a = || term("a", false);
        let b = || term("b", false);
        let either = vec![group(vec![a()], &[]), group(vec![b()], &[])];
        for typed in ["a+b", "a + b", "a +b", "a+ b", "a++b", "+a + + b+"] {
            assert_eq!(parse(typed), either, "{typed}");
        }
        assert_eq!(
            parse("a B+c"),
            [
                group(vec![a(), b()], &[]),
                group(vec![term("c", false)], &[]),
            ]
        );
        assert_eq!(
            parse("a + b -C"),
            [group(vec![a()], &[]), group(vec![b()], &["c"]),]
        );
        // A dash inside a word is part of it, and only the first of two leaves out.
        assert_eq!(
            parse("fix-it --release"),
            [group(vec![term("fix-it", false)], &["-release"],)]
        );
        assert_eq!(
            parse("\"C++\" \"-x  y\" -\"a b\""),
            [group(
                vec![term("c++", true), term("-x  y", true)],
                &["a b"],
            )]
        );
        // A quote also ends the word before it.
        assert_eq!(
            parse("a\"b\"c"),
            [group(vec![a(), term("b", true), term("c", false)], &[],)]
        );
        assert_eq!(parse("\"a b"), [group(vec![term("a b", true)], &[])]);
        assert_eq!(parse("a - b"), [group(vec![a(), b()], &[])]);
        for nothing in ["", " ", "+", "-", "\"", "\"\"", "-\"\"", "- + -"] {
            assert_eq!(parse(nothing), [], "{nothing}");
        }
    }

    #[test]
    fn words_are_joined_by_and_or_and_not() {
        let tasks = [
            task(1, "", "cargo build"),
            task(2, "", "cargo test"),
            task(3, "", "cargo build test"),
            task(4, "", "make docs"),
        ];
        let found = |typed: &str| {
            let mut ids = find(typed, &tasks);
            ids.sort_unstable();
            ids
        };
        assert_eq!(found("\"cargo build\" test"), [3]);
        assert_eq!(found("\"cargo build\" + \"cargo test\""), [1, 2, 3]);
        assert_eq!(found("-\"cargo build\""), [2, 4]);
        assert_eq!(found("cargo -build"), [2]);
        // Not before and, and and before or.
        assert_eq!(found("cargo build + docs"), [1, 3, 4]);
        assert_eq!(found("docs + test -build"), [2, 4]);
        assert_eq!(found("-cargo + -docs"), [1, 2, 3, 4]);
        assert_eq!(found("cargo - build"), [1, 3]);
    }

    #[test]
    fn quoted_text_has_to_be_there_as_typed() {
        let tasks = [task(1, "Build Libs", "make")];
        for typed in ["\"build libs\"", "\"uild li\"", "\"LIBS\""] {
            assert_eq!(find(typed, &tasks), [1], "{typed}");
        }
        for typed in [
            "\"biuld\"",
            "\"libs build\"",
            "\"build  libs\"",
            "\"biuld\" libs",
            // Also not as one typo in the line as a whole.
            "biuld \"libs\"",
            "\"buld\" make",
        ] {
            let expected: &[u64] = if typed == "biuld \"libs\"" { &[1] } else { &[] };
            assert_eq!(find(typed, &tasks), expected, "{typed}");
        }
        let short = [task(2, "run it", "make")];
        assert_eq!(find("run ot", &short), [2]);
        assert_eq!(find("run \"ot\"", &short), [0u64; 0]);
    }

    #[test]
    fn a_word_is_left_out_wherever_it_is_as_typed() {
        let mut one = task(1, "lint", "make");
        one.spec.set_env.insert("FLAVOUR".into(), "umami".into());
        one.force_env_names(vec!["CARGO_HOME".into()]);
        let tasks = [one, task(2, "link", "make")];
        let kept = Kept::new(["echo zanzibar".to_string()]);
        let found = |typed: &str| super::find(typed, &tasks, |id| (id == 1).then_some(&kept));
        for typed in ["-lint", "-INT", "-umami", "-cargo_home", "-zanzibar"] {
            assert_eq!(found(typed), [2], "{typed}");
        }
        // Neither a typo nor a part of the name of an inherited variable.
        for typed in ["-lont", "-cargo", "-zanzibr"] {
            assert_eq!(found(typed), [2, 1], "{typed}");
        }
    }

    #[test]
    fn a_task_has_to_match_one_side_of_a_plus() {
        let tasks = [
            task(1, "deploy", "make"),
            task(2, "deploi", "make"),
            task(3, "", "make"),
            task(4, "deploy docs", "make"),
        ];
        // Those that only lack a word come after those that have one.
        assert_eq!(find("deploy + -zzz", &tasks), [4, 1, 2, 3]);
        assert_eq!(find("-zzz + deploy", &tasks), [4, 1, 2, 3]);
        assert_eq!(find("-zzz", &tasks), [4, 3, 2, 1]);
        // The words of both sides are counted.
        assert_eq!(find("deploi + deploy", &tasks), [4, 2, 1]);
        assert_eq!(find("\"deploy docs\"", &tasks), [4]);
        assert_eq!(find("\"deploy\"", &tasks), [4, 1]);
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
        task.force_env_names(vec!["CARGO_HOME".into()]);
        task.force_state(State::Failed);
        task.force_exit_code(Some(93));
        task.force_note(Some("ran out of walnuts".into()));
        task.submitted_ms = 0;
        task.force_started(Some(422_000));
        task.force_finished(1_159_000);
        task.force_texts(
            "2001-02-03 04:05:06",
            "2011-12-13 14:15:16",
            "2021-10-22 23:24:25",
        );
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
            "\"--retain\"",
            "mauve",
            "\"--colour\"",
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
        task.force_state(State::Running);
        for typed in ["7m 02s", "12m 17s"] {
            assert_eq!(find(typed, std::slice::from_ref(&task)), [0u64; 0]);
        }
        // One that never started waited until it ended.
        let mut task = full();
        task.force_state(State::Cancelled);
        task.force_started(None);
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
            "\"--retain\" mauvf",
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
    fn a_variable_a_task_was_only_given_is_found_by_its_whole_name() {
        let mut waiting = task(1, "", "make");
        waiting.force_env(Some(
            [("CARGO_HOME".into(), "/opt/inherited".into())].into(),
        ));
        let tasks = [waiting];
        assert_eq!(find("Cargo_Home", &tasks), [1]);
        for typed in ["cargo", "cargo_hom", "inherited"] {
            assert_eq!(find(typed, &tasks), [0u64; 0], "{typed}");
        }
        // Also once only its names are left.
        let mut ended = tasks[0].clone();
        ended.force_state(State::Succeeded);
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
        // What the queue view shows comes before what it does not.
        let named = [task(1, "", "make"), task(2, "zanzibar", "make")];
        let found = super::find("zanzibar", &named, |id| (id == 1).then_some(&kept));
        assert_eq!(found, [2, 1]);
    }

    #[test]
    fn each_place_in_what_is_kept_is_counted() {
        let kept = Kept::new(["zlib lib".to_string(), "a libs".to_string()]);
        assert_eq!(kept.count("lib"), 3);
        assert_eq!(kept.count("labs"), 0);
        assert!(kept.has("zlib") && !kept.has("labs"));
    }

    /// Each comes before the next by one count only, and is older, so that the
    /// order is not that of the ids.
    fn each_closer_by_one_count() -> Vec<Task> {
        let set = |task: &mut Task, value: &str| {
            task.spec.set_env.insert("V".into(), value.into());
        };
        let mut unshown = task(5, "", "make");
        set(&mut unshown, "test test test");
        let mut less = task(6, "", "make");
        set(&mut less, "test test");
        vec![
            task(1, "test test", "make"),
            task(2, "test tset", "make"),
            {
                let mut task = task(3, "test", "make");
                set(&mut task, "test");
                task
            },
            task(4, "test", "make"),
            unshown,
            less,
        ]
    }

    #[test]
    fn the_tasks_with_the_most_matches_come_first() {
        let tasks = each_closer_by_one_count();
        assert_eq!(find("test", &tasks), [1, 2, 3, 4, 5, 6]);
        // More typos than another has exact matches do not count first.
        let tasks = [task(1, "test", "make"), task(2, "tset tset tset", "make")];
        assert_eq!(find("test", &tasks), [1, 2]);
    }

    #[test]
    fn a_typo_in_what_is_shown_comes_before_exact_matches_elsewhere() {
        let mut elsewhere = task(2, "", "make");
        elsewhere.spec.key = "test test".into();
        let tasks = [task(1, "tset", "make"), elsewhere];
        assert_eq!(find("test", &tasks), [1, 2]);
    }

    #[test]
    fn exact_matches_in_the_whole_task_come_before_all_of_them() {
        // A typo counts in what is not shown only in such a folder.
        let hidden = |id, cwd: &str| {
            let mut task = task(id, "", "make");
            task.spec.worktree = Some("/tree".into());
            task.spec.cwd = cwd.into();
            task
        };
        let set = |id, value: &str| {
            let mut task = task(id, "", "make");
            task.spec.set_env.insert("V".into(), value.into());
            task
        };
        let tasks = [
            hidden(1, "/test/tset/tset"),
            set(2, "test"),
            set(3, "test test"),
        ];
        assert_eq!(find("test", &tasks), [3, 1, 2]);
    }

    #[test]
    fn a_variable_a_task_was_given_counts_as_an_exact_match() {
        let mut set = task(1, "", "make");
        set.spec.set_env.insert("X".into(), "flavour".into());
        let mut given = task(2, "", "make");
        given.force_env_names(vec!["FLAVOUR".into()]);
        given.spec.prepended = vec![("LIB".into(), "/opt".into())];
        let tasks = [set, given];
        assert_eq!(find("flavour", &tasks), [2, 1]);
        assert_eq!(matching("flavour", &tasks), [2, 1]);
    }

    #[test]
    fn the_folder_is_shown_only_without_a_worktree() {
        let mut inside = task(1, "", "make");
        inside.spec.cwd = "/test".into();
        let mut hidden = task(2, "", "make");
        hidden.spec.cwd = "/test".into();
        hidden.spec.worktree = Some("/tree".into());
        assert_eq!(find("test", &[inside, hidden]), [1, 2]);
    }

    #[test]
    fn tasks_with_as_many_matches_come_newest_first() {
        let tasks = [task(1, "lint", "make"), task(2, "", "make lint")];
        assert_eq!(find("lint", &tasks), [2, 1]);
    }

    #[test]
    fn a_variable_set_for_a_task_is_counted_once() {
        let mut set = task(1, "", "make");
        set.spec.set_env.insert("FLAVOUR".into(), "umami".into());
        set.force_env_names(vec!["FLAVOUR".into()]);
        let mut other = task(2, "", "make");
        other.spec.set_env.insert("FLAVOUR".into(), "salt".into());
        let tasks = [set, other];
        assert_eq!(find("flavour", &tasks), [2, 1]);
        assert_eq!(matching("flavour", &tasks), [2, 1]);
        // By the name alone, of the one that has it among those it was given.
        assert_eq!(matching("^flavour$", &tasks), [1]);
    }

    fn matching(pattern: &str, tasks: &[Task]) -> Vec<u64> {
        super::matching(&Query::new(pattern, true).unwrap(), tasks, |_| None)
    }

    #[test]
    fn a_query_reads_words_unless_an_expression_is_asked_for() {
        let tasks = [task(1, "", "make all"), task(2, "", "a.c")];
        let found =
            |typed, regex| super::matching(&Query::new(typed, regex).unwrap(), &tasks, |_| None);
        assert_eq!(found("all make", false), [1]);
        assert_eq!(found("all make", true), [0u64; 0]);
        assert_eq!(found("a.c", false), [2]);
        assert_eq!(found("m.ke", true), [1]);
        for regex in [false, true] {
            assert_eq!(found("", regex), [0u64; 0]);
        }
    }

    #[test]
    fn spaces_plus_minus_and_quotes_mean_what_an_expression_makes_of_them() {
        let tasks = [
            task(1, "", "make  -j"),
            task(2, "", "echo \"hi\""),
            task(3, "", "cc"),
        ];
        assert_eq!(matching("  ", &tasks), [1]);
        assert_eq!(matching("-j", &tasks), [1]);
        assert_eq!(matching("\"hi\"", &tasks), [2]);
        assert_eq!(matching("^c+$", &tasks), [3]);
        assert_eq!(matching("make|cc", &tasks), [3, 1]);
    }

    #[test]
    fn an_expression_takes_no_notice_of_the_case_of_any_letter() {
        let mut noted = task(2, "x", "make");
        noted.force_note(Some("ÄNGEN ÄR ÖPPEN".into()));
        let tasks = [task(1, "Åke Bygger", "make"), noted];
        assert_eq!(matching("åKE b", &tasks), [1]);
        assert_eq!(matching(r"\bäNGEN\b \w+ öppen", &tasks), [2]);
        let kept = Kept::new(["echo Örn".to_string()]);
        let query = Query::new("ÖRN", true).unwrap();
        assert_eq!(super::matching(&query, &tasks[..1], |_| Some(&kept)), [1]);
    }

    #[test]
    fn what_is_no_expression_says_why() {
        let error = Query::new("make(", true).unwrap_err();
        assert!(error.contains("unclosed group"), "{error}");
        // Too large once built.
        let error = Query::new(r"\w{1000}{1000}", true).unwrap_err();
        assert!(error.contains("size limit"), "{error}");
        // Only valid with more around it.
        assert!(Query::new("a)|(b", true).is_err());
        // As words it is only text.
        assert!(Query::new("make(", false).is_ok());
    }

    #[test]
    fn a_very_long_expression_is_refused_rather_than_cut_short() {
        let longest = "å".repeat(LONGEST_QUERY);
        assert!(Query::new(&longest, true).is_ok());
        let error = Query::new(&format!("{longest}å"), true).unwrap_err();
        assert!(error.contains("at most 200 characters"), "{error}");
    }

    #[test]
    fn all_that_a_task_says_about_itself_is_searched_by_an_expression() {
        let tasks = [full()];
        for pattern in [
            "^7$",
            "^#7$",
            "NIGHTLY",
            "make.all",
            "kestrel",
            "flavour=um",
            "lint\\.ps1",
            "^cargo_home$",
            "(?x) walnuts # a comment",
        ] {
            assert_eq!(matching(pattern, &tasks), [7], "{pattern}");
        }
    }

    #[test]
    fn an_expression_finds_an_inherited_variable_only_by_its_whole_name() {
        let mut waiting = task(1, "", "make");
        waiting.force_env(Some(
            [("CARGO_HOME".into(), "/opt/inherited".into())].into(),
        ));
        let tasks = [waiting];
        assert_eq!(matching("cargo.home", &tasks), [1]);
        for pattern in ["cargo", "argo_home", "inherited"] {
            assert_eq!(matching(pattern, &tasks), [0u64; 0], "{pattern}");
        }
    }

    #[test]
    fn an_expression_matches_the_lines_of_what_is_kept() {
        let tasks = [task(1, "", "make")];
        let kept = Kept::new(["first\r\nsecond line\r\nlast".to_string()]);
        let found = |pattern| {
            let query = Query::new(pattern, true).unwrap();
            super::matching(&query, &tasks, |_| Some(&kept))
        };
        assert_eq!(found("^second line$"), [1]);
        assert_eq!(found("^first$"), [1]);
        assert_eq!(found("^line"), [0u64; 0]);
    }

    #[test]
    fn an_expression_orders_by_its_matches_too() {
        let tasks = each_closer_by_one_count();
        // All its matches are exact.
        assert_eq!(matching("t(es|se)t", &tasks), [2, 1, 3, 4, 5, 6]);
        // The number of a task counts once.
        let tasks = [task(12, "", "make"), task(13, "12", "make")];
        assert_eq!(matching("12", &tasks), [13, 12]);
        assert_eq!(matching("^12$", &tasks), [13, 12]);
    }

    #[test]
    fn a_match_of_no_text_finds_a_task_and_is_counted_once_in_each_text() {
        let tasks = [task(1, "", "make make make"), task(2, "", "make")];
        assert_eq!(matching("^", &tasks), [2, 1]);
        assert_eq!(matching("x*$", &tasks), [2, 1]);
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
    use crate::testing;

    fn find(query: &str, tasks: &[Task]) -> Vec<u64> {
        super::find(query, tasks, |_| None)
    }

    fn task(id: u64, name: &str) -> Task {
        let spec = Spec {
            name: Some(name.into()),
            ..testing::spec(&["make"])
        };
        crate::testing::queued(id, spec)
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

    /// No two share a letter, so that none is taken for another with typos.
    const WORDS: [&str; 4] = ["αααα", "ββββ", "γγγγ", "δδδδ"];

    /// One thing typed: a word, or a quoted pair of them, which may be left out.
    #[derive(Clone, Debug)]
    struct Part {
        not: bool,
        quoted: bool,
        text: String,
    }

    impl Part {
        fn typed(&self) -> String {
            let not = if self.not { "-" } else { "" };
            let quote = if self.quoted { "\"" } else { "" };
            format!("{not}{quote}{}{quote}", self.text)
        }
    }

    fn part() -> impl Strategy<Value = Part> {
        let words = prop::collection::vec(prop::sample::select(&WORDS[..]), 1..3);
        (any::<bool>(), any::<bool>(), words).prop_map(|(not, quoted, words)| Part {
            not,
            // Only quotes keep two words together.
            quoted: quoted || words.len() > 1,
            text: words.join(" "),
        })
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

        /// Against counts of what each task was made with: exact and misspelled
        /// words in its name, and exact ones in a value that is not shown.
        #[test]
        fn tasks_are_ordered_by_their_matches_and_then_newest_first(
            word in prop::sample::select(vec!["αβγδ", "αβγδε", "αβγδεζη"]),
            counts in prop::collection::vec((0usize..4, 0usize..4, 0usize..4), 1..10),
            regex in any::<bool>(),
        ) {
            let mut misspelled: Vec<char> = word.chars().collect();
            misspelled[2] = 'ж';
            let misspelled: String = misspelled.into_iter().collect();
            let mut tasks = Vec::new();
            let mut expected = Vec::new();
            for (id, &(exact, typos, unshown)) in (1..).zip(&counts) {
                let name = [vec![word; exact], vec![&misspelled; typos]].concat();
                let mut task = task(id, &name.join(" "));
                let value = vec![word; unshown].join(" ");
                task.spec.set_env.insert("GREEK".into(), value);
                tasks.push(task);
                // An expression finds no typos.
                let typos = if regex { 0 } else { typos };
                let shown = (exact, exact + typos);
                let all = (exact + unshown, exact + typos + unshown);
                if all.1 > 0 {
                    expected.push((shown, all, id));
                }
            }
            expected.sort_unstable();
            expected.reverse();
            let expected: Vec<u64> = expected.into_iter().map(|(.., id)| id).collect();
            let query = Query::new(word, regex).unwrap();
            prop_assert_eq!(matching(&query, &tasks, |_| None), expected, "{:?}", counts);
        }

        #[test]
        fn a_word_is_in_at_least_as_many_places_as_it_is_as_typed(
            word in "[abc]{1,8}",
            text in "[abc ]{0,30}",
        ) {
            let word: Vec<char> = word.chars().collect();
            let text: Vec<char> = text.chars().collect();
            let found = places(&word, &text);
            prop_assert!(found >= occurrences(&word, &text));
            prop_assert!(found <= text.len());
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
            typed in crate::testing::text(&[" ", "a", "é", "İ", "-", "+", "\"", "build"]),
            name in crate::testing::text(&[" ", "a", "é", "İ", "-", "+", "\"", "build"]),
        ) {
            let tasks = [task(1, &name)];
            prop_assert!(find(&typed, &tasks).len() <= 1);
        }

        /// Against what the words of a name alone say.
        #[test]
        fn and_or_not_and_quotes_find_what_they_say(
            names in prop::collection::vec(prop::sample::subsequence(&WORDS[..], 0..=4).prop_shuffle(), 1..8),
            sides in prop::collection::vec(prop::collection::vec(part(), 1..4), 1..4),
            spaces in prop::collection::vec(" {0,2}", 6),
        ) {
            let names: Vec<String> = names.iter().map(|words| words.join(" ")).collect();
            let tasks: Vec<Task> =
                (1..).zip(&names).map(|(id, name)| task(id, name)).collect();
            let mut typed = String::new();
            for (at, side) in sides.iter().enumerate() {
                if at > 0 {
                    typed += &format!("{}+{}", spaces[at * 2], spaces[at * 2 + 1]);
                }
                let side: Vec<String> = side.iter().map(Part::typed).collect();
                typed += &side.join(" ");
            }
            let matches = |name: &str| {
                sides.iter().any(|side| {
                    side.iter().all(|part| name.contains(&part.text) != part.not)
                })
            };
            let expected: Vec<u64> = (1..)
                .zip(&names)
                .filter_map(|(id, name)| matches(name).then_some(id))
                .collect();
            let mut found = find(&typed, &tasks);
            found.sort_unstable();
            prop_assert_eq!(found, expected, "{} in {:?}", typed, names);
        }

        #[test]
        fn a_word_left_out_is_in_no_result(
            names in prop::collection::vec("[a-c]{1,5}( [a-c]{1,5}){0,2}", 1..8),
            wanted in "[a-c]{0,3}",
            unwanted in "[a-c]{1,3}",
        ) {
            let tasks: Vec<Task> =
                (1..).zip(&names).map(|(id, name)| task(id, name)).collect();
            for id in find(&format!("{wanted} -{unwanted}"), &tasks) {
                let name = &names[id as usize - 1];
                prop_assert!(!name.contains(&unwanted), "{}", name);
            }
        }

        #[test]
        fn a_task_is_found_by_its_number_and_any_part_of_its_time(
            id in 1u64..100_000,
            ms in 0u64..4_000_000_000_000,
            from in prop::sample::select(vec![0usize, 5, 8, 11, 14]),
            to in prop::sample::select(vec![4usize, 7, 10, 13, 16, 19]),
        ) {
            let mut task = task(id, "x");
            task.force_texts(&date_text(ms), "", "");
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
            shown.force_note(Some(text.clone()));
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

        /// Against what the names alone say, in either case of letters.
        #[test]
        fn an_expression_of_plain_letters_finds_the_names_that_have_them(
            names in prop::collection::vec("[αβγΑΒΓ.+*(]{1,8}", 1..8),
            wanted in "[αβγΑΒΓ.+*(]{1,3}",
        ) {
            let tasks: Vec<Task> =
                (1..).zip(&names).map(|(id, name)| task(id, name)).collect();
            let expected: Vec<u64> = (1..)
                .zip(&names)
                .filter_map(|(id, name)| {
                    name.to_lowercase().contains(&wanted.to_lowercase()).then_some(id)
                })
                .collect();
            let query = Query::new(&regex::escape(&wanted), true).unwrap();
            let mut found = matching(&query, &tasks, |_| None);
            found.sort_unstable();
            prop_assert_eq!(found, expected, "{} in {:?}", wanted, names);
        }

        #[test]
        fn any_text_is_an_expression_or_says_why_not(
            typed in crate::testing::text(&[" ", "a", "é", "(", ")", "[", "*", "|", "\\", "?x", "#"]),
        ) {
            match Query::new(&typed, true) {
                Ok(query) => {
                    prop_assert!(matching(&query, &[task(1, &typed)], |_| None).len() <= 1);
                }
                Err(error) => prop_assert!(!error.is_empty()),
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
