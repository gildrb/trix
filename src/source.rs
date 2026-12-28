use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::Deserialize;

use crate::{Platform, check_name, output};

#[derive(Clone, Copy, Debug, Default, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Source {
    #[default]
    Origin,
    Checkout,
}

pub(crate) struct Repository {
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
    pub(crate) source: Source,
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

    pub(crate) fn describe(&self, commit: &str, active: Option<&str>) -> Result<()> {
        let dirty = output(self.git().args(["status", "--porcelain"]))?;
        let checkout = match self.source {
            Source::Origin => {
                println!("origin/{}: {commit}", self.branch);
                output(self.git().args(["rev-parse", "HEAD"]))?
            }
            Source::Checkout => {
                let tracking = format!("refs/remotes/origin/{}", self.branch);
                let upstream =
                    output(
                        self.git()
                            .args(["for-each-ref", "--format=%(objectname)", &tracking]),
                    )?;
                if !upstream.is_empty() {
                    println!("Last fetched origin/{}: {upstream}", self.branch);
                }
                commit.to_owned()
            }
        };
        println!("Checkout: {checkout}");
        if !dirty.is_empty() {
            println!("Local edits (dirty, not deployed):\n{dirty}");
        }
        if active == Some(commit) {
            println!("Running the selected revision.");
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
                "--oneline",
                "--max-count=12",
                &format!("{active}...{commit}"),
            ]))?;
            println!("Changes (< running only, > candidate only; latest 12):\n{changes}");
        } else {
            println!("Running revision not available locally. Use preview to compare closures.");
        }
        Ok(())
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
            Source::Checkout => String::new(),
        };
        let attr = match platform {
            Platform::Darwin => format!("darwinConfigurations.{}.system", self.host),
            Platform::Linux => format!(
                "nixosConfigurations.{}.config.system.build.toplevel",
                self.host
            ),
        };
        let flake = format!("git+file://{path}?rev={commit}{reference}#{attr}");
        let system = output(
            Command::new("nix")
                .args(["build", "--out-link"])
                .arg(link)
                .args(["--print-out-paths", "--no-update-lock-file", &flake]),
        )?;
        let system = PathBuf::from(system);
        ensure!(
            link.canonicalize()? == system,
            "Build output does not match the candidate link"
        );
        Ok(system)
    }
}
