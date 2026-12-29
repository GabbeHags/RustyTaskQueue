//! Which release of rtq is the latest one. A release is a tag published under
//! the repository's releases on GitHub; a tag alone is not one, so git cannot
//! tell and GitHub is asked.

use std::ffi::OsString;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

/// Where releases are looked up. Tests stand in for it, so that they need no
/// network.
pub trait Releases {
    /// The tag of the latest release, or none if nothing is released yet.
    fn latest(&self) -> Result<Option<String>>;
}

/// The releases of this program's repository, asked for with `curl`, which
/// Windows, macOS and most Linux systems come with.
pub struct GitHub {
    curl: OsString,
    url: String,
}

impl GitHub {
    pub fn new() -> GitHub {
        // Set by the tests, which answer in place of GitHub. It only chooses the
        // tag: the code is still built from the repository.
        let url =
            std::env::var("RTQ_RELEASES_URL").unwrap_or_else(|_| url(env!("CARGO_PKG_REPOSITORY")));
        GitHub {
            curl: "curl".into(),
            url,
        }
    }
}

impl Default for GitHub {
    fn default() -> GitHub {
        GitHub::new()
    }
}

impl Releases for GitHub {
    fn latest(&self) -> Result<Option<String>> {
        let mut curl = Command::new(&self.curl);
        // First, where it keeps the user's curl settings from being read.
        curl.arg("--disable");
        // A proxy does not reach a server of this computer.
        if self.url.starts_with("http://127.0.0.1:") {
            curl.args(["--noproxy", "*"]);
        }
        let output = curl
            .args(["--silent", "--show-error", "--location", "--max-time", "30"])
            .args(["--user-agent", "rtq"])
            .args(["--header", "Accept: application/vnd.github+json"])
            // The status goes after the answer, on a line of its own.
            .args(["--write-out", "\n%{http_code}"])
            .arg(&self.url)
            .stdin(Stdio::null())
            .output()
            .context("cannot run curl, which looks up the latest release")?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            bail!("cannot look up the latest release: {}", why.trim());
        }
        let said = String::from_utf8_lossy(&output.stdout);
        let (body, status) = said.rsplit_once('\n').unwrap_or(("", &said));
        read(status.trim(), body).context("cannot look up the latest release")
    }
}

/// The tag of the latest release. While there is none it says what to do
/// instead.
pub fn latest(releases: &dyn Releases) -> Result<String> {
    releases.latest()?.ok_or_else(|| {
        anyhow!(
            "there is no release of rtq yet; `rtq update --dev` installs the newest code on main"
        )
    })
}

/// Where GitHub tells the latest release of `repository`. Drafts and
/// prereleases are never that one.
fn url(repository: &str) -> String {
    let name = repository.trim_start_matches("https://github.com/");
    format!("https://api.github.com/repos/{name}/releases/latest")
}

/// What GitHub's answer says.
fn read(status: &str, body: &str) -> Result<Option<String>> {
    match status {
        "200" => {
            let answer: serde_json::Value =
                serde_json::from_str(body).context("GitHub's answer is not JSON")?;
            match answer["tag_name"].as_str() {
                Some(tag) if !tag.is_empty() => Ok(Some(tag.to_string())),
                _ => bail!("GitHub's answer names no tag"),
            }
        }
        // What it answers for a repository without a release.
        "404" => Ok(None),
        "403" | "429" => {
            bail!("GitHub answered {status}; it may have had too many requests, so try later")
        }
        _ => bail!("GitHub answered {status}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{serve, time_limit};

    fn asked(url: String) -> Result<Option<String>> {
        GitHub {
            url,
            ..GitHub::new()
        }
        .latest()
    }

    #[test]
    fn the_latest_release_is_the_tag_that_github_names() {
        let _limit = time_limit();
        let url = serve("200 OK", r#"{"tag_name":"v1.2.3","name":"1.2.3"}"#);
        assert_eq!(asked(url).unwrap(), Some("v1.2.3".to_string()));
        assert_eq!(asked(serve("404 Not Found", "{}")).unwrap(), None);
    }

    #[test]
    fn an_answer_that_names_no_release_is_said() {
        let _limit = time_limit();
        for (status, body, wanted) in [
            ("500 Oh", "", "GitHub answered 500"),
            (
                "403 Forbidden",
                "",
                "403; it may have had too many requests",
            ),
            ("429 Slow", "", "429; it may have had too many requests"),
            ("200 OK", "<html>", "not JSON"),
            ("200 OK", "{}", "names no tag"),
            ("200 OK", r#"{"tag_name":""}"#, "names no tag"),
        ] {
            let e = asked(serve(status, body)).unwrap_err();
            let said = format!("{e:#}");
            assert!(
                said.starts_with("cannot look up the latest release: "),
                "{said}"
            );
            assert!(said.contains(wanted), "{said}");
        }
    }

    #[test]
    fn a_server_that_cannot_be_reached_is_said() {
        let _limit = time_limit();
        // Nothing listens on port 1.
        let e = asked("http://127.0.0.1:1/".to_string()).unwrap_err();
        let said = e.to_string();
        assert!(
            said.starts_with("cannot look up the latest release: curl"),
            "{said}"
        );
        let none = GitHub {
            curl: "rtq-no-such-curl".into(),
            ..GitHub::new()
        };
        assert!(
            none.latest()
                .unwrap_err()
                .to_string()
                .contains("cannot run curl")
        );
    }

    #[test]
    fn having_no_release_points_to_the_newest_code() {
        struct Answers(Option<&'static str>);
        impl Releases for Answers {
            fn latest(&self) -> Result<Option<String>> {
                Ok(self.0.map(str::to_string))
            }
        }
        assert_eq!(latest(&Answers(Some("v1"))).unwrap(), "v1");
        let e = latest(&Answers(None)).unwrap_err().to_string();
        assert!(
            e.contains("no release") && e.contains("rtq update --dev"),
            "{e}"
        );
    }

    #[test]
    fn releases_are_looked_up_in_this_programs_repository() {
        assert_eq!(
            url("https://github.com/a/b"),
            "https://api.github.com/repos/a/b/releases/latest"
        );
        assert_eq!(GitHub::default().url, url(env!("CARGO_PKG_REPOSITORY")));
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{serve, time_limit};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]

        /// Whatever a server answers, a tag is only taken from a success, and
        /// only "not found" means that nothing is released.
        #[test]
        fn only_a_success_names_a_release(
            status in prop_oneof![Just(200u16), Just(404), 201u16..600],
            tag in "v[0-9]{1,3}(\\.[0-9]{1,3}){0,2}",
        ) {
            let _limit = time_limit();
            // These send curl elsewhere.
            prop_assume!(!(300..400).contains(&status));
            let body = serde_json::json!({ "tag_name": tag }).to_string();
            let answer = GitHub {
                url: serve(&format!("{status} X"), &body),
                ..GitHub::new()
            }
            .latest();
            match status {
                200 => prop_assert_eq!(answer.unwrap(), Some(tag)),
                404 => prop_assert_eq!(answer.unwrap(), None),
                _ => prop_assert!(answer.is_err()),
            }
        }

        #[test]
        fn any_answer_is_read_without_a_crash(status in ".{0,5}", body in ".{0,200}") {
            let _ = read(&status, &body);
        }
    }
}
