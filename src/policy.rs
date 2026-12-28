use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::read_json;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Rollback {
    #[default]
    Automatic,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Baseline,
    Guard,
    Verify,
}

#[derive(Debug, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Policy {
    pub(crate) revision: Option<String>,
    pub(crate) required_paths: Vec<PathBuf>,
    verify_paths: Vec<PathBuf>,
    verify_links: BTreeMap<PathBuf, PathBuf>,
    pub(crate) known_hashes: BTreeMap<PathBuf, Vec<String>>,
    checks: BTreeMap<String, Vec<String>>,
    pub(crate) guards: BTreeMap<String, Vec<String>>,
    units: Vec<String>,
    user_units: BTreeMap<String, Vec<String>>,
    http: BTreeMap<String, String>,
    pub(crate) stateful_units: Vec<String>,
    pub(crate) rollback: Rollback,
    pub(crate) startup_grace_seconds: u64,
    pub(crate) activation_name: String,
    pub(crate) install_bootloader: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            revision: None,
            required_paths: Vec::new(),
            verify_paths: Vec::new(),
            verify_links: BTreeMap::new(),
            known_hashes: BTreeMap::new(),
            checks: BTreeMap::new(),
            guards: BTreeMap::new(),
            units: Vec::new(),
            user_units: BTreeMap::new(),
            http: BTreeMap::new(),
            stateful_units: Vec::new(),
            rollback: Rollback::Automatic,
            startup_grace_seconds: 60,
            activation_name: "trix".into(),
            install_bootloader: false,
        }
    }
}

impl Policy {
    pub(crate) fn load(system: &Path) -> Result<Option<Self>> {
        let file = system.join("etc/trix.json");
        if !file.try_exists()? {
            return Ok(None);
        }
        let policy: Self = read_json(&file)?;
        crate::check_name(&policy.activation_name)?;
        Ok(Some(policy))
    }

    pub(crate) fn check(
        &self,
        phase: Phase,
        specialisation: Option<&str>,
        as_root: bool,
    ) -> Result<()> {
        let mut failures = Vec::new();
        let mut probes = Vec::new();
        let (label, commands) = match phase {
            Phase::Baseline => ("baseline", &self.checks),
            Phase::Verify => ("verify", &self.checks),
            Phase::Guard => ("guard", &self.guards),
        };
        for (name, args) in commands {
            let (program, arguments) = args.split_first().context("empty check command")?;
            ensure!(
                Path::new(program).is_absolute(),
                "{name}: expected an absolute executable"
            );
            let mut probe = Command::new("timeout");
            probe
                .args(["-k", "2", "15"])
                .arg(program)
                .args(arguments)
                .env("TRIX_PHASE", label)
                .env("TRIX_SPECIALISATION", specialisation.unwrap_or_default());
            probes.push((name.as_str(), probe));
        }
        if phase != Phase::Guard {
            for path in &self.verify_paths {
                if !path.try_exists()? {
                    failures.push(format!("Missing: {}", path.display()));
                }
            }
            for (link, expected) in &self.verify_links {
                if !link.is_symlink() || link.canonicalize()? != expected.canonicalize()? {
                    failures.push(format!(
                        "{} does not link to {}",
                        link.display(),
                        expected.display()
                    ));
                }
            }
            for unit in &self.units {
                probes.push((unit, unit_probe(unit, None, as_root)));
            }
            for (user, units) in &self.user_units {
                for unit in units {
                    probes.push((unit, unit_probe(unit, Some(user), as_root)));
                }
            }
            for (name, url) in &self.http {
                let mut probe = Command::new("curl");
                probe.args([
                    "--disable",
                    "--noproxy",
                    "*",
                    "--proto",
                    "=http,https",
                    "--fail",
                    "--silent",
                    "--show-error",
                    "--max-time",
                    "5",
                    "--url",
                    url,
                ]);
                probes.push((name, probe));
            }
        }
        // Bound fan-out even when a host declares hundreds of checks. Report
        // every failed probe, in policy order, rather than only the fastest.
        for chunk in probes.chunks_mut(8) {
            thread::scope(|scope| -> Result<()> {
                let jobs: Vec<_> = chunk
                    .iter_mut()
                    .map(|(name, probe)| {
                        (
                            *name,
                            scope.spawn(|| {
                                probe.stdin(Stdio::null()).stdout(Stdio::null());
                                if !as_root {
                                    probe.stderr(Stdio::null());
                                }
                                probe.status()
                            }),
                        )
                    })
                    .collect();
                for (name, job) in jobs {
                    let status = job
                        .join()
                        .map_err(|_| anyhow::anyhow!("{name} probe panicked"))?
                        .with_context(|| format!("starting probe {name}"))?;
                    if !status.success() {
                        failures.push(format!("{name} ({status})"));
                    }
                }
                Ok(())
            })?;
        }
        ensure!(
            failures.is_empty(),
            "{label} failed: {}",
            failures.join(", ")
        );
        Ok(())
    }
}

fn unit_probe(unit: &str, user: Option<&str>, as_root: bool) -> Command {
    let mut probe = Command::new("timeout");
    probe.args(["-k", "2", "5", "systemctl"]);
    if let Some(user) = user {
        probe.arg("--user");
        if as_root {
            probe.arg("--machine").arg(format!("{user}@.host"));
        }
    }
    probe.args(["is-active", "--quiet", "--", unit]);
    probe
}
