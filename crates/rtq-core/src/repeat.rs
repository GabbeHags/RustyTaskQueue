//! The runs of a task given with `--repeat`: what each did, and what they add up
//! to. No side effects.

/// How the runs of a task have gone so far.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    /// How many runs were asked for.
    times: u32,
    passed: u32,
    /// The numbers of the runs that failed.
    failed: Vec<u32>,
    /// The exit code of the first run that failed.
    first_code: Option<i32>,
}

impl Tally {
    pub fn new(times: u32) -> Tally {
        Tally {
            times,
            ..Tally::default()
        }
    }

    /// Takes in how one run ended. A run without an exit code, such as one that
    /// could not start, failed.
    pub fn add(&mut self, run: u32, passed: bool, code: Option<i32>) {
        if passed {
            self.passed += 1;
            return;
        }
        if self.failed.is_empty() {
            self.first_code = code;
        }
        self.failed.push(run);
    }

    pub fn all_passed(&self) -> bool {
        self.failed.is_empty()
    }

    /// The exit code of the task: never 0 when a run failed.
    pub fn code(&self) -> i32 {
        match self.all_passed() {
            true => 0,
            false => self.first_code.filter(|&code| code != 0).unwrap_or(1),
        }
    }

    /// Such as `48 of 50 runs passed`.
    pub fn summary(&self) -> String {
        let ran = self.passed + self.failed.len() as u32;
        let passed = self.passed;
        match ran < self.times {
            false => format!("{passed} of {ran} runs passed"),
            true => format!(
                "{passed} of {ran} runs passed, stopped before all {}",
                self.times
            ),
        }
    }

    /// The summary, and which runs to look for in the log.
    pub fn log_line(&self) -> String {
        let failed: Vec<String> = self.failed.iter().map(u32::to_string).collect();
        match failed.is_empty() {
            true => self.summary(),
            false => format!("{}; failed: {}", self.summary(), failed.join(", ")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Tally;

    #[test]
    fn runs_are_counted_and_the_failed_ones_named() {
        let mut tally = Tally::new(4);
        tally.add(1, true, Some(0));
        assert_eq!((tally.all_passed(), tally.code()), (true, 0));
        assert_eq!(tally.log_line(), "1 of 1 runs passed, stopped before all 4");
        tally.add(2, false, Some(3));
        tally.add(3, false, Some(5));
        tally.add(4, true, Some(0));
        assert_eq!((tally.all_passed(), tally.code()), (false, 3));
        assert_eq!(tally.summary(), "2 of 4 runs passed");
        assert_eq!(tally.log_line(), "2 of 4 runs passed; failed: 2, 3");
    }

    #[test]
    fn a_failed_run_without_an_exit_code_still_fails_the_task() {
        for code in [None, Some(0)] {
            let mut tally = Tally::new(1);
            tally.add(1, false, code);
            assert_eq!(tally.code(), 1);
        }
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::Tally;

    proptest! {
        /// However the runs go, and however many of them there were before the
        /// task was ended, the count is of those, the failed ones are named, and
        /// the exit code is 0 only when none failed.
        #[test]
        fn a_tally_says_what_the_runs_did(
            runs in prop::collection::vec(prop::option::of(any::<Option<i32>>()), 0..50),
            left in 0..3u32,
        ) {
            // None is a run that passed, and else the exit code of a failed one.
            let times = runs.len() as u32 + left;
            let mut tally = Tally::new(times);
            for (run, failed) in (1..).zip(&runs) {
                tally.add(run, failed.is_none(), failed.unwrap_or(Some(0)));
            }
            let failed: Vec<String> = (1..)
                .zip(&runs)
                .filter(|(_, failed): &(u32, _)| failed.is_some())
                .map(|(run, _)| run.to_string())
                .collect();
            let ran = runs.len();
            let mut summary = format!("{} of {ran} runs passed", ran - failed.len());
            if left > 0 {
                summary += &format!(", stopped before all {times}");
            }
            prop_assert_eq!(tally.summary(), summary.clone());
            prop_assert_eq!(tally.all_passed(), failed.is_empty());
            prop_assert_eq!(tally.code() == 0, failed.is_empty());
            if !failed.is_empty() {
                summary += &format!("; failed: {}", failed.join(", "));
            }
            prop_assert_eq!(tally.log_line(), summary);
        }
    }
}
