//! Which release of rtq is the latest one, and the program it has attached for
//! this system. A release is a tag published under the repository's releases on
//! GitHub; a tag alone is not one, so git cannot tell and GitHub is asked. All
//! of it is done here, so that an update needs no other program.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use ureq::tls::{RootCerts, TlsConfig};

use crate::platform;

/// How long an answer about a release may take.
const ASK_LIMIT: Duration = Duration::from_secs(30);

/// How long the download of one file may take, on a slow line too: 15 minutes.
const DOWNLOAD_LIMIT: Duration = Duration::from_secs(900);

/// Far more than the program will ever be, so that a server cannot fill the
/// disk.
const LARGEST_PROGRAM: u64 = 500 << 20;

/// A published release and the files attached to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    pub files: Vec<Attached>,
}

/// A file of a release, and where it is downloaded from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attached {
    pub name: String,
    pub url: String,
}

/// Where releases are looked up. Tests stand in for it, so that they need no
/// network.
pub trait Releases {
    /// The latest release, or none if nothing is released yet.
    fn latest(&self) -> Result<Option<Release>>;
}

/// The name of the program that a release has for this system, such as
/// `rtq-x86_64-windows.exe`. Its checksum is the file of that name with
/// `.sha256` after it.
pub fn program_name() -> String {
    use std::env::consts::{ARCH, EXE_SUFFIX, OS};
    format!("rtq-{ARCH}-{OS}{EXE_SUFFIX}")
}

/// The releases of this program's repository on GitHub.
#[derive(Clone, Debug)]
pub struct GitHub {
    /// Where the latest release is told.
    url: String,
}

impl GitHub {
    pub fn new() -> GitHub {
        // Points the whole update at another server, downloads included, so
        // that tests need no network and a release can be tried beforehand.
        let url =
            std::env::var("RTQ_RELEASES_URL").unwrap_or_else(|_| url(env!("CARGO_PKG_REPOSITORY")));
        GitHub { url }
    }

    /// The commit that a tag or branch is at.
    pub fn commit(&self, name: &str) -> Result<String> {
        // Beside the releases, on GitHub and on a server that stands in for it.
        let base = self
            .url
            .strip_suffix("releases/latest")
            .unwrap_or(&self.url);
        let url = format!("{}/commits/{name}", base.trim_end_matches('/'));
        let mut answer = self.get(&url, "application/vnd.github.sha", ASK_LIMIT)?;
        let status = answer.status().as_u16();
        if status != 200 {
            bail!("GitHub answered {status}");
        }
        let said = answer.body_mut().read_to_string()?;
        let commit = said.trim();
        if commit.len() < 7 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("GitHub's answer is not a commit");
        }
        Ok(commit.to_ascii_lowercase())
    }

    /// Downloads the program that `release` has for this system into `folder`,
    /// and says where it is. A file is left only when it matches its checksum.
    pub fn download(&self, release: &Release, folder: &Path) -> Result<PathBuf> {
        let name = program_name();
        let program = self.attached(release, &name)?;
        let checksum = self.attached(release, &format!("{name}.sha256"))?;
        let failed = |what: &str| format!("cannot download {what}, so nothing was changed");
        let mut answer = self
            .fetch(&checksum.url, ASK_LIMIT)
            .with_context(|| failed(&checksum.name))?;
        let text = answer
            .body_mut()
            .read_to_string()
            .with_context(|| failed(&checksum.name))?;
        let wanted = checksum_in(&text)
            .with_context(|| format!("{} holds no SHA-256 checksum", checksum.name))?;

        let path = folder.join(format!("rtq{}", std::env::consts::EXE_SUFFIX));
        let got = self
            .save(&program.url, &path)
            .with_context(|| failed(&name));
        let checked = got.and_then(|got| match got == wanted {
            true => platform::make_executable(&path).context("cannot make it a program"),
            false => bail!("{name} does not match its checksum, so nothing was changed"),
        });
        if let Err(e) = checked {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(path)
    }

    fn attached<'a>(&self, release: &'a Release, name: &str) -> Result<&'a Attached> {
        release
            .files
            .iter()
            .find(|f| f.name == name)
            .ok_or_else(|| {
                anyhow!(
                    "release {} has no {name} attached; `rtq update --dev` builds the newest code \
                 on main",
                    release.tag
                )
            })
    }

    /// Writes what is at `url` to `path`, and gives its checksum.
    fn save(&self, url: &str, path: &Path) -> Result<String> {
        let mut answer = self.fetch(url, DOWNLOAD_LIMIT)?;
        let mut body = answer
            .body_mut()
            .with_config()
            .limit(LARGEST_PROGRAM)
            .reader();
        let mut file =
            File::create(path).with_context(|| format!("cannot write {}", path.display()))?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 1 << 16];
        loop {
            let read = body.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            file.write_all(&buffer[..read])
                .with_context(|| format!("cannot write {}", path.display()))?;
        }
        Ok(hex(&hash.finalize()))
    }

    /// A file of a release, which has to be there.
    fn fetch(&self, url: &str, limit: Duration) -> Result<ureq::http::Response<ureq::Body>> {
        let answer = self.get(url, "application/octet-stream", limit)?;
        let status = answer.status().as_u16();
        if status != 200 {
            bail!("the server answered {status}");
        }
        Ok(answer)
    }

    /// Asks for `url`, following redirects. The proxy of the environment is
    /// used, except for a server of this computer, which it does not reach.
    fn get(
        &self,
        url: &str,
        accept: &str,
        limit: Duration,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        // `ring` is deprecated for having no post-quantum key exchange. What is
        // asked for here is public, and the provider that has it takes more
        // tools to build from source.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        // The system's certificates, as a company's proxy may bring its own.
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(provider))
            .build();
        let mut config = ureq::Agent::config_builder()
            .tls_config(tls)
            // What a status means is for the caller to say.
            .http_status_as_error(false)
            // Nothing that was asked for safely leads to what is not.
            .https_only(self.url.starts_with("https://"))
            .timeout_global(Some(limit))
            .user_agent("rtq");
        if url.starts_with("http://127.0.0.1:") {
            config = config.proxy(None);
        }
        let agent: ureq::Agent = config.build().into();
        Ok(agent.get(url).header("Accept", accept).call()?)
    }
}

impl Default for GitHub {
    fn default() -> GitHub {
        GitHub::new()
    }
}

impl Releases for GitHub {
    fn latest(&self) -> Result<Option<Release>> {
        let ask = || {
            let mut answer = self.get(&self.url, "application/vnd.github+json", ASK_LIMIT)?;
            let status = answer.status().as_u16();
            let body = answer.body_mut().read_to_string()?;
            read(status, &body)
        };
        ask().context("cannot look up the latest release")
    }
}

/// The latest release. While there is none it says what to do instead.
pub fn latest(releases: &dyn Releases) -> Result<Release> {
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
fn read(status: u16, body: &str) -> Result<Option<Release>> {
    match status {
        200 => {
            let answer: serde_json::Value =
                serde_json::from_str(body).context("GitHub's answer is not JSON")?;
            let tag = match answer["tag_name"].as_str() {
                Some(tag) if !tag.is_empty() => tag.to_string(),
                _ => bail!("GitHub's answer names no tag"),
            };
            let files = answer["assets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|file| {
                    Some(Attached {
                        name: file["name"].as_str()?.to_string(),
                        url: file["browser_download_url"].as_str()?.to_string(),
                    })
                })
                .collect();
            Ok(Some(Release { tag, files }))
        }
        // What it answers for a repository without a release.
        404 => Ok(None),
        403 | 429 => {
            bail!("GitHub answered {status}; it may have had too many requests, so try later")
        }
        _ => bail!("GitHub answered {status}"),
    }
}

/// The checksum in what `sha256sum` writes, which is the checksum and the name
/// of the file, or in the checksum alone.
fn checksum_in(text: &str) -> Option<String> {
    let first = text.split_whitespace().next()?;
    let is_one = first.len() == 64 && first.bytes().all(|b| b.is_ascii_hexdigit());
    // PowerShell writes it in capitals.
    is_one.then(|| first.to_ascii_lowercase())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What stands in for GitHub in the tests of this file and of `upgrade.rs`.
#[cfg(test)]
pub(crate) mod scripted {
    use super::*;
    use crate::testing::{Answer, serve_paths};

    pub fn at(url: String) -> GitHub {
        GitHub { url }
    }

    pub fn checksum(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    /// A release with `program` and `checksum` attached, on a server of its own.
    pub fn release(program: Answer, checksum: &str) -> (GitHub, Release) {
        let name = program_name();
        let sums = format!("{name}.sha256");
        let server = serve_paths(vec![
            ("/program".to_string(), program),
            ("/sum".to_string(), Answer::ok(checksum.as_bytes())),
        ]);
        let release = Release {
            tag: "v1.2.3".into(),
            files: vec![
                Attached {
                    name,
                    url: format!("{server}program"),
                },
                Attached {
                    name: sums,
                    url: format!("{server}sum"),
                },
            ],
        };
        (at(server), release)
    }
}

#[cfg(test)]
mod tests {
    use super::scripted::{at, checksum, release};
    use super::*;
    use crate::testing::{Answer, Folder, serve, serve_paths, time_limit};

    fn asked(url: String) -> Result<Option<Release>> {
        at(url).latest()
    }

    #[test]
    fn the_latest_release_has_the_tag_and_files_that_github_names() {
        let _limit = time_limit();
        let body = r#"{"tag_name":"v1.2.3","name":"1.2.3","assets":[
            {"name":"a","browser_download_url":"https://x.invalid/a"},
            {"name":"no url"}
        ]}"#;
        let wanted = Release {
            tag: "v1.2.3".into(),
            files: vec![Attached {
                name: "a".into(),
                url: "https://x.invalid/a".into(),
            }],
        };
        assert_eq!(asked(serve("200 OK", body)).unwrap(), Some(wanted));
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
        assert_eq!(said, "cannot look up the latest release");
    }

    #[test]
    fn a_redirect_is_followed() {
        let _limit = time_limit();
        let target = serve("200 OK", r#"{"tag_name":"v2"}"#);
        let moved = serve_paths(vec![("/".to_string(), Answer::moved(&target))]);
        assert_eq!(asked(moved).unwrap().unwrap().tag, "v2");
    }

    #[test]
    fn the_commit_is_asked_for_beside_the_releases() {
        let _limit = time_limit();
        let server = serve_paths(vec![
            (
                "/r/commits/v1".to_string(),
                Answer::ok(b"0123456789ABCDEF\n"),
            ),
            ("/r/commits/short".to_string(), Answer::ok(b"012345")),
            // As short as git ever makes one.
            ("/r/commits/seven".to_string(), Answer::ok(b"0123456")),
            (
                "/r/commits/text".to_string(),
                Answer::ok(b"<html>page</html>"),
            ),
        ]);
        for url in [format!("{server}r/releases/latest"), format!("{server}r/")] {
            let github = at(url);
            assert_eq!(github.commit("v1").unwrap(), "0123456789abcdef");
            assert!(github.commit("short").is_err());
            assert_eq!(github.commit("seven").unwrap(), "0123456");
            assert!(github.commit("text").is_err());
            let e = github.commit("none").unwrap_err();
            assert_eq!(e.to_string(), "GitHub answered 404");
        }
    }

    #[test]
    fn a_release_without_a_program_for_this_system_is_said() {
        let _limit = time_limit();
        let folder = Folder::new();
        let (github, whole) = release(Answer::ok(b"new"), &checksum(b"new"));
        for missing in 0..2 {
            let mut release = whole.clone();
            let name = release.files.remove(missing).name;
            let e = github.download(&release, folder.path()).unwrap_err();
            let said = e.to_string();
            assert!(
                said.starts_with(&format!("release v1.2.3 has no {name} attached")),
                "{said}"
            );
        }
    }

    #[test]
    fn what_does_not_match_its_checksum_is_not_kept() {
        let _limit = time_limit();
        for (program, sum, wanted) in [
            (
                Answer::ok(b"new"),
                checksum(b"other"),
                "does not match its checksum",
            ),
            (
                Answer::cut_off(b"new"),
                checksum(b"new"),
                "cannot download rtq-",
            ),
            (
                Answer::status("500 Oh"),
                checksum(b"new"),
                "the server answered 500",
            ),
            (
                Answer::ok(b"new"),
                "half".to_string(),
                "holds no SHA-256 checksum",
            ),
        ] {
            let folder = Folder::new();
            let (github, release) = release(program, &sum);
            let e = github.download(&release, folder.path()).unwrap_err();
            let said = format!("{e:#}");
            assert!(said.contains(wanted), "{said}");
            let left = std::fs::read_dir(folder.path()).unwrap().count();
            assert_eq!(left, 0, "{said}");
        }
    }

    #[test]
    fn the_checksum_is_read_as_sha256sum_and_powershell_write_it() {
        let sum = checksum(b"abc");
        assert_eq!(
            sum,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        for text in [
            sum.clone(),
            format!("{sum}  rtq-x86_64-linux\n"),
            format!("{}\r\n", sum.to_ascii_uppercase()),
        ] {
            assert_eq!(checksum_in(&text), Some(sum.clone()), "{text}");
        }
        for text in ["", "  ", &sum[1..], &format!("{}g", &sum[1..])] {
            assert_eq!(checksum_in(text), None, "{text}");
        }
    }

    #[test]
    fn having_no_release_points_to_the_newest_code() {
        struct Answers(Option<&'static str>);
        impl Releases for Answers {
            fn latest(&self) -> Result<Option<Release>> {
                Ok(self.0.map(|tag| Release {
                    tag: tag.into(),
                    files: Vec::new(),
                }))
            }
        }
        assert_eq!(latest(&Answers(Some("v1"))).unwrap().tag, "v1");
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

    #[test]
    fn what_was_asked_for_safely_is_not_fetched_unsafely() {
        let _limit = time_limit();
        let plain = serve("200 OK", "new");
        let github = at("https://example.invalid/releases/latest".to_string());
        let e = github.fetch(&plain, ASK_LIMIT).unwrap_err().to_string();
        assert!(e.contains("https"), "{e}");
    }
}

#[cfg(test)]
mod properties {
    use proptest::prelude::*;

    use super::scripted::{at, checksum, release};
    use super::*;
    use crate::testing::{Answer, Folder, serve, time_limit};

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
            // These send the request elsewhere.
            prop_assume!(!(300..400).contains(&status));
            let body = serde_json::json!({ "tag_name": tag }).to_string();
            let answer = at(serve(&format!("{status} X"), &body)).latest();
            match status {
                200 => prop_assert_eq!(answer.unwrap().unwrap().tag, tag),
                404 => prop_assert_eq!(answer.unwrap(), None),
                _ => prop_assert!(answer.is_err()),
            }
        }

        /// A download gives exactly the released program, or leaves nothing:
        /// however much of it arrives, and whichever byte of it is changed.
        #[test]
        fn only_the_whole_and_unchanged_program_is_kept(
            program in proptest::collection::vec(any::<u8>(), 1..200_000),
            harm in 0..3,
            at_byte: prop::sample::Index,
        ) {
            let _limit = time_limit();
            let mut sent = program.clone();
            let answer = match harm {
                0 => Answer::ok(&sent),
                1 => {
                    let byte = at_byte.index(sent.len());
                    sent[byte] ^= 1;
                    Answer::ok(&sent)
                }
                _ => Answer::cut_off_after(&sent, at_byte.index(sent.len())),
            };
            let folder = Folder::new();
            let (github, release) = release(answer, &checksum(&program));
            match github.download(&release, folder.path()) {
                Ok(path) => {
                    prop_assert_eq!(harm, 0);
                    prop_assert_eq!(std::fs::read(path).unwrap(), program);
                }
                Err(e) => {
                    prop_assert!(harm != 0, "{:#}", e);
                    prop_assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
                }
            }
        }

        #[test]
        fn any_answer_is_read_without_a_crash(status: u16, body in ".{0,200}") {
            let _ = read(status, &body);
            let _ = checksum_in(&body);
        }
    }
}
