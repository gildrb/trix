use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize};

use crate::{Platform, check_name, output};

#[derive(Clone, Copy, Debug, Default, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    #[default]
    Origin,
    Checkout,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SourceInfo {
    pub(crate) checkout: String,
    pub(crate) upstream: Option<String>,
    pub(crate) dirty: Vec<String>,
    pub(crate) commits: Option<Vec<String>>,
    pub(crate) remaining: usize,
}

pub(crate) struct Repository {
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
    pub(crate) source: Source,
    pub(crate) impure: bool,
    pub(crate) host: String,
}

impl Repository {
    fn git(&self) -> Command {
        let mut git = Command::new("git");
        git.arg("-C").arg(&self.path);
        git
    }

    pub(crate) fn resolve(&self) -> Result<String> {
        check_name(&self.host)?;
        let reference = match self.source {
            Source::Checkout => String::from("HEAD"),
            Source::Origin => {
                output(
                    self.git()
                        .args(["check-ref-format", "--branch", &self.branch]),
                )?;
                let remote = format!("refs/remotes/origin/{}", self.branch);
                output(self.git().args([
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "origin",
                    &format!("+refs/heads/{}:{remote}", self.branch),
                ]))?;
                remote
            }
        };
        output(
            self.git()
                .args(["rev-parse", "--verify", &format!("{reference}^{{commit}}")]),
        )
    }

    pub(crate) fn describe(
        &self,
        commit: &str,
        active: Option<&str>,
        details: bool,
    ) -> Result<SourceInfo> {
        let dirty = output(self.git().args(["status", "--porcelain"]))?
            .lines()
            .map(str::to_owned)
            .collect();
        let (checkout, upstream) = match self.source {
            Source::Origin => (
                output(self.git().args(["rev-parse", "HEAD"]))?,
                Some(commit.to_owned()),
            ),
            Source::Checkout => {
                let tracking = format!("refs/remotes/origin/{}", self.branch);
                let refs = output(self.git().args([
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    &tracking,
                ]))?;
                let upstream = refs.lines().find_map(|line| {
                    let (revision, name) = line.split_once(' ')?;
                    (name == tracking).then(|| revision.to_owned())
                });
                (commit.to_owned(), upstream)
            }
        };
        let (commits, remaining) = if active == Some(commit) {
            (Some(Vec::new()), 0)
        } else if let Some(active) = active
            && active.len() == 40
            && active.bytes().all(|c| c.is_ascii_hexdigit())
            && self
                .git()
                .args(["cat-file", "-e", &format!("{active}^{{commit}}")])
                .output()?
                .status
                .success()
        {
            let changes = output(self.git().args([
                "log",
                "--left-right",
                "--no-color",
                "--no-decorate",
                "--no-show-signature",
                "--no-notes",
                "--format=%m%h %<(160,trunc)%s",
                &format!("{active}...{commit}"),
            ]))?;
            let mut lines = changes.lines();
            let limit = if details { 500 } else { 5 };
            let commits = lines
                .by_ref()
                .take(limit)
                .map(|line| {
                    let line = line.trim_end();
                    // A merge subject can include a remote URL with embedded credentials.
                    let line = if line.contains("://") {
                        line.split_once(' ').map_or(line, |(id, _)| id)
                    } else {
                        line
                    };
                    line.chars().filter(|c| !c.is_control()).collect()
                })
                .collect();
            (Some(commits), lines.count())
        } else {
            (None, 0)
        };
        Ok(SourceInfo {
            checkout,
            upstream,
            dirty,
            commits,
            remaining,
        })
    }

    pub(crate) fn build(&self, platform: Platform, commit: &str, link: &Path) -> Result<PathBuf> {
        const RESERVED: &AsciiSet = &CONTROLS
            .add(b' ')
            .add(b'%')
            .add(b'#')
            .add(b'?')
            .add(b'&')
            .add(b'+');
        let repo = self.path.canonicalize()?;
        let path = utf8_percent_encode(
            repo.to_str().context("checkout path is not UTF-8")?,
            RESERVED,
        );
        let reference = match self.source {
            Source::Origin => format!(
                "&ref=refs/remotes/origin/{}",
                utf8_percent_encode(&self.branch, RESERVED)
            ),
            Source::Checkout => String::from("&ref=HEAD"),
        };
        let attr = match platform {
            Platform::Darwin => format!("darwinConfigurations.{}.system", self.host),
            Platform::Linux => format!(
                "nixosConfigurations.{}.config.system.build.toplevel",
                self.host
            ),
        };
        let flake = format!("git+file://{path}?rev={commit}{reference}#{attr}");
        let mut build = Command::new("nix");
        build.arg("build");
        if self.impure {
            build.arg("--impure");
        }
        let system = PathBuf::from(output(build.arg("--out-link").arg(link).args([
            "--print-out-paths",
            "--no-update-lock-file",
            &flake,
        ]))?);
        ensure!(
            link.canonicalize()? == system,
            "Build output does not match the candidate link"
        );
        Ok(system)
    }
}
