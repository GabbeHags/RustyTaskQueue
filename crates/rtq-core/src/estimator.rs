//! Asking a program of the submitter's how long a task will take.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rtq_sys::ProcessTree;

/// After how long to say that the answer is still waited for: 10 seconds, a
/// minute, and then every minute. It is never ended for being slow.
pub fn warnings() -> impl Iterator<Item = Duration> {
    let minutes = (1..).map(|minute| Duration::from_secs(minute * 60));
    std::iter::once(Duration::from_secs(10)).chain(minutes)
}

/// Runs `file` in the task's folder and environment, with `args` and then the
/// task's command as its arguments, and reads the number of seconds it prints. None when it prints
/// nothing, which says that it does not know. `waiting` is called with each of
/// the times in `warn_at` that passes before it ends.
pub fn ask(
    file: &Path,
    args: &[String],
    command_line: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    warn_at: impl IntoIterator<Item = Duration>,
    mut waiting: impl FnMut(Duration),
) -> Result<Option<u64>> {
    let mut command = Command::new(file);
    command
        .args(args)
        .args(command_line)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    // A tree, so that what it started does not outlive it or keep the pipe open.
    let (mut child, tree) = ProcessTree::spawn(&mut command).context("cannot run it")?;
    let pipe = child.stdout.take().context("cannot read what it prints")?;
    let (sender, printed) = mpsc::channel();
    // Read while it runs: one that fills the pipe would otherwise never end.
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut bytes = Vec::new();
        // Far more than a number needs. The rest is read and dropped.
        let read = pipe.by_ref().take(4096).read_to_end(&mut bytes);
        let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        let _ = sender.send(read.map(|_| bytes));
    });
    let started = Instant::now();
    let mut warn_at = warn_at.into_iter().peekable();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some(passed) = warn_at.next_if(|time| started.elapsed() >= *time) {
            waiting(passed);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // What it left running would keep the pipe open.
    tree.kill();
    if !status.success() {
        bail!("it ended with {status}");
    }
    let bytes = printed
        .recv_timeout(Duration::from_secs(1))
        .context("what it printed did not end")??;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match seconds(text) {
        Some(secs) => Ok(Some(secs)),
        None => bail!("it did not print a number of seconds, such as 90"),
    }
}

/// A whole or decimal number, rounded up. Read digit by digit: a float would
/// lose a small fraction of a large number.
fn seconds(text: &str) -> Option<u64> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !digits(whole) || !digits(fraction) {
        return None;
    }
    let whole: u64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    whole.checked_add(u64::from(fraction.bytes().any(|b| b != b'0')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fraction_rounds_up_and_nothing_else_is_taken() {
        for (text, secs) in [
            ("90", 90),
            ("90.0", 90),
            ("90.01", 91),
            ("0.2", 1),
            (".5", 1),
            ("0", 0),
        ] {
            assert_eq!(seconds(text), Some(secs), "{text}");
        }
        for text in ["", ".", "90s", "-1", "+1", "1e3", "1.2.3", "nan", "1 2"] {
            assert_eq!(seconds(text), None, "{text}");
        }
    }

    #[test]
    fn a_slow_one_is_waited_for_and_warned_about() {
        let (program, args) = if cfg!(windows) {
            ("cmd", ["/c", "ping -n 4 127.0.0.1 >nul & echo 5"])
        } else {
            ("sh", ["-c", "sleep 3; echo 5"])
        };
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let env = std::env::vars().collect();
        let program = which::which(program).unwrap();
        let warn_at = [1, 2, 600].map(Duration::from_secs);
        let mut warned = Vec::new();
        let secs = ask(
            &program,
            &args,
            &[],
            &std::env::temp_dir(),
            &env,
            warn_at,
            |passed| warned.push(passed.as_secs()),
        )
        .unwrap();
        assert_eq!(secs, Some(5));
        assert_eq!(warned, [1, 2]);
    }

    #[test]
    fn warnings_come_at_ten_seconds_and_then_each_minute() {
        let secs: Vec<u64> = warnings().take(4).map(|time| time.as_secs()).collect();
        assert_eq!(secs, [10, 60, 120, 180]);
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::seconds;
    use crate::testing;

    const PIECES: &[&str] = &[
        "0",
        "5",
        "9",
        "18446744073709551615",
        ".",
        "-",
        "+",
        "e",
        " ",
        "\n",
        "\0",
        "s",
        // A digit, but not an ASCII one.
        "٥",
    ];

    /// Whole numbers that fit, often one that is small or at the very top.
    fn whole() -> impl Strategy<Value = u64> {
        prop_oneof![0..1000u64, any::<u64>(), u64::MAX - 2..=u64::MAX]
    }

    proptest! {
        #[test]
        fn any_text_is_read_without_a_panic(text in testing::text(PIECES)) {
            seconds(&text);
        }

        #[test]
        fn a_decimal_number_is_rounded_up(
            zeros in "0{0,30}",
            whole in whole(),
            fraction in prop_oneof!["0{0,30}", "[0-9]{0,30}", "0{20,40}[1-9]"],
        ) {
            let expected = whole.checked_add(u64::from(fraction.contains(|c| c != '0')));
            prop_assert_eq!(seconds(&format!("{zeros}{whole}.{fraction}")), expected);
            prop_assert_eq!(seconds(&format!("{zeros}{whole}")), Some(whole));
            // With nothing before the point there is nothing but the fraction.
            if !fraction.is_empty() {
                let up = u64::from(fraction.contains(|c| c != '0'));
                prop_assert_eq!(seconds(&format!(".{fraction}")), Some(up));
            }
        }

        #[test]
        fn a_number_that_is_too_large_is_refused(
            number in prop_oneof![
                (u128::from(u64::MAX) + 1..).prop_map(|number| number.to_string()),
                // More than any integer type holds.
                "[1-9][0-9]{39,200}",
            ],
            fraction in "(\\.[0-9]{0,10})?",
        ) {
            prop_assert_eq!(seconds(&format!("{number}{fraction}")), None);
        }
    }
}
