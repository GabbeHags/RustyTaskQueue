//! The version of the config file's format: reading it, bringing an older file
//! up to date, and backing up the file that is replaced.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use crate::store::Config;

/// Changes the settings of one version into those of the next.
pub(crate) type Step = fn(&mut toml::Table);

/// The first step is from version 1 to 2. There are none yet: the format stays
/// version 1 until the first proper release.
pub(crate) const STEPS: &[Step] = &[];

/// The newest version, which is the one written.
pub const CONFIG_VERSION: u32 = latest(STEPS);

pub(crate) const fn latest(steps: &[Step]) -> u32 {
    steps.len() as u32 + 1
}

/// The settings of a config file, and the version it was written in.
#[derive(Debug)]
pub(crate) struct Parsed {
    pub config: Config,
    pub version: u32,
}

/// Reads a config file, bringing an older one up to date in memory only.
pub(crate) fn parse(path: &Path, text: &str, steps: &[Step]) -> Result<Parsed> {
    let bad = || format!("bad config {}", path.display());
    // Loosely first: a newer version may have settings this one does not know,
    // and the message must be about the version, not about those.
    let mut table: toml::Table = toml::from_str(text).with_context(bad)?;
    let latest = latest(steps);
    let version = match table.remove("version") {
        None => 1,
        Some(toml::Value::Integer(version)) if version > i64::from(latest) => {
            let supported = match latest {
                1 => "version 1".into(),
                latest => format!("versions 1 to {latest}"),
            };
            bail!(
                "config version {version} of {} is not supported: rtq {} supports {supported}. \
                 Update rtq, or restore a backup.",
                path.display(),
                crate::VERSION
            );
        }
        Some(toml::Value::Integer(version)) if version >= 1 => version as u32,
        Some(other) => {
            return Err(anyhow!("version is a whole number from 1, not {other}")).with_context(bad);
        }
    };
    let parsed = if version == latest {
        // From the text, so that an error can show the line.
        toml::from_str::<Config>(text)
    } else {
        for step in &steps[version as usize - 1..] {
            step(&mut table);
        }
        table.try_into::<Config>()
    };
    let config = parsed.map_err(|e| {
        let hint = match e.message().starts_with("unknown field") {
            true => " (the file may come from a newer rtq)",
            false => "",
        };
        anyhow::Error::new(e).context(bad() + hint)
    })?;
    Ok(Parsed { config, version })
}

/// The settings as the file is written.
pub(crate) fn file_text(config: &Config, steps: &[Step]) -> Result<String> {
    let settings = toml::to_string(config)?;
    Ok(format!("version = {}\n{settings}", latest(steps)))
}

/// Keeps a file of an older version next to it, never over an earlier backup.
pub(crate) fn back_up(path: &Path, version: u32, bytes: &[u8]) -> Result<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut number = 1;
    loop {
        let backup = path.with_file_name(match number {
            1 => format!("{name}.v{version}.bak"),
            number => format!("{name}.v{version}.{number}.bak"),
        });
        let failed = || format!("cannot back up the config to {}", backup.display());
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&backup);
                    return Err(e).with_context(failed);
                }
                return Ok(backup);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e).with_context(failed),
        }
    }
}
