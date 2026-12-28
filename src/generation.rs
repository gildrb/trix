use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{Paths, Policy, check_name, read_json};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) active: PathBuf,
    pub(crate) boot: PathBuf,
    pub(crate) number: u64,
    pub(crate) specialisation: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Candidate {
    pub(crate) base: PathBuf,
    pub(crate) target: PathBuf,
    pub(crate) generation: Option<u64>,
}

fn number(link: &Path) -> Option<u64> {
    link.file_name()?
        .to_str()?
        .strip_prefix("system-")?
        .strip_suffix("-link")?
        .parse()
        .ok()
}

pub(crate) fn generation(paths: &Paths, number: u64) -> Result<PathBuf> {
    paths
        .profile
        .with_file_name(format!("system-{number}-link"))
        .canonicalize()
        .with_context(|| format!("reading system generation {number}"))
}

pub(crate) fn selected(base: &Path, specialisation: Option<&str>) -> Result<PathBuf> {
    match specialisation {
        None => Ok(base.to_owned()),
        Some(name) => {
            check_name(name)?;
            base.join("specialisation")
                .join(name)
                .canonicalize()
                .with_context(|| format!("missing specialisation {name} in {}", base.display()))
        }
    }
}

impl Snapshot {
    pub(crate) fn capture(paths: &Paths) -> Result<Self> {
        let active = paths
            .current
            .canonicalize()
            .context("cannot resolve /run/current-system; install a system generation first")?;
        let link = paths
            .profile
            .read_link()
            .context("reading the system profile")?;
        let number = number(&link).context("expected a system-N-link profile")?;
        let boot = generation(paths, number)?;
        ensure!(
            paths.profile.canonicalize()? == boot,
            "System profile changed while reading it"
        );
        let specialisation = detect_mode(paths, &active, &boot)?;
        Ok(Self {
            active,
            boot,
            number,
            specialisation,
        })
    }

    pub(crate) fn unchanged(&self, paths: &Paths) -> Result<()> {
        ensure!(
            Self::capture(paths)? == *self,
            "System changed during review. Preview again."
        );
        Ok(())
    }
}

fn detect_mode(paths: &Paths, active: &Path, boot: &Path) -> Result<Option<String>> {
    if active == boot {
        return Ok(None);
    }
    let marker = paths.etc.join("specialisation");
    if marker.is_file() {
        let name = fs::read_to_string(marker)?;
        check_name(name.trim())?;
        return Ok(Some(name.trim().to_owned()));
    }
    let directory = boot.join("specialisation");
    if directory.try_exists()? {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.path().canonicalize()? == active {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid specialisation name"))?;
                check_name(&name)?;
                return Ok(Some(name));
            }
        }
    }
    Ok(None)
}

#[derive(Deserialize)]
struct Version {
    #[serde(rename = "configurationRevision")]
    revision: Option<String>,
}

pub(crate) fn revision(system: &Path, policy: Option<&Policy>) -> Result<Option<String>> {
    let version = system.join("darwin-version.json");
    if version.try_exists()? {
        return Ok(read_json::<Version>(&version)?.revision);
    }
    Ok(policy.and_then(|policy| policy.revision.clone()))
}

pub(crate) fn retained(paths: &Paths) -> Result<Vec<u64>> {
    let mut numbers = Vec::new();
    for entry in fs::read_dir(paths.profile.parent().context("invalid profile path")?)? {
        let entry = entry?;
        if let Some(id) = number(&entry.path())
            && entry.file_type()?.is_symlink()
        {
            numbers.push(id);
        }
    }
    numbers.sort_unstable_by(|a, b| b.cmp(a));
    Ok(numbers)
}

#[derive(Serialize)]
pub(crate) struct Generation {
    pub(crate) generation: u64,
    pub(crate) revision: Option<String>,
    pub(crate) path: PathBuf,
    pub(crate) selected: bool,
}

pub(crate) fn history(paths: &Paths, old: &Snapshot) -> Result<Vec<Generation>> {
    retained(paths)?
        .into_iter()
        .map(|id| {
            let path = generation(paths, id)?;
            let policy = Policy::load(&path)?;
            Ok(Generation {
                generation: id,
                revision: revision(&path, policy.as_ref())?,
                path,
                selected: id == old.number,
            })
        })
        .collect()
}
