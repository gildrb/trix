mod darwin;
mod generation;
mod nixos;
mod policy;
mod source;

use std::env;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde::Deserialize;

use generation::{Candidate, Snapshot, generation, history, retained, revision, selected};
use policy::{Phase, Policy, Rollback};
use source::{Repository, Source};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Platform {
    Linux,
    Darwin,
}

#[derive(Parser)]
#[command(version, about, name = "trix")]
struct Cli {
    /// Git checkout containing the flake
    #[arg(long, global = true)]
    repo: Option<PathBuf>,
    /// Key in nixosConfigurations or darwinConfigurations
    #[arg(long, global = true)]
    host: Option<String>,
    /// Branch to fetch from origin
    #[arg(long, global = true)]
    branch: Option<String>,
    /// Deploy a fetched branch (default) or committed local HEAD
    #[arg(long, global = true, value_enum)]
    source: Option<Source>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Compare the active system, profile, checkout and deployment source
    Status,
    /// Show retained generations without fetching or building
    History,
    /// Check the running generation and declared health probes
    Verify,
    /// Build and compare without switching
    Preview {
        /// Include privileged NixOS dry activation and detailed host report
        #[arg(long)]
        details: bool,
    },
    /// Review and confirm the exact generation before activation
    Switch {
        /// Supervise a stateful NixOS change without automatic downgrade
        #[arg(long)]
        stateful: bool,
    },
    /// Restore the preceding retained generation without fetching or rebuilding
    Rollback {
        /// Supervise a stateful NixOS rollback
        #[arg(long)]
        stateful: bool,
    },
    /// Prepare a pending generation without activation; notify on macOS
    Prebuild,
    #[command(hide = true)]
    Activate(nixos::Worker),
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    repository: Option<PathBuf>,
    command: Option<String>,
    branch: Option<String>,
    host: Option<String>,
    source: Source,
    status_command: Option<PathBuf>,
    preview_command: Option<PathBuf>,
    policy: Policy,
}

struct Paths {
    current: PathBuf,
    profile: PathBuf,
    etc: PathBuf,
    state: PathBuf,
}

impl Paths {
    fn new(root: &Path) -> Self {
        Self {
            current: root.join("run/current-system"),
            profile: root.join("nix/var/nix/profiles/system"),
            etc: root.join("etc"),
            state: PathBuf::new(),
        }
    }
}

fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "Invalid name: {name:?}"
    );
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))
}

fn run(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("starting {:?}", command.get_program()))?;
    ensure!(status.success(), "{:?}: {status}", command.get_program());
    Ok(())
}

fn output(command: &mut Command) -> Result<String> {
    let result = command
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("starting {:?}", command.get_program()))?;
    ensure!(
        result.status.success(),
        "{:?}: {}",
        command.get_program(),
        result.status
    );
    let mut text = String::from_utf8(result.stdout)?;
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    Ok(text)
}

fn repository(cli: &Cli, settings: &Settings, platform: Platform) -> Result<Repository> {
    let host = match cli.host.as_ref().or(settings.host.as_ref()) {
        Some(host) => host.clone(),
        None => match platform {
            Platform::Darwin => output(Command::new("scutil").args(["--get", "LocalHostName"]))?,
            Platform::Linux => fs::read_to_string("/proc/sys/kernel/hostname")?
                .trim()
                .to_owned(),
        },
    };
    let default = match platform {
        Platform::Darwin => "/etc/nix-darwin",
        Platform::Linux => "/etc/nixos",
    };
    Ok(Repository {
        path: cli
            .repo
            .as_ref()
            .or(settings.repository.as_ref())
            .cloned()
            .unwrap_or_else(|| default.into()),
        branch: cli
            .branch
            .as_ref()
            .or(settings.branch.as_ref())
            .cloned()
            .unwrap_or_else(|| "main".into()),
        source: cli.source.unwrap_or(settings.source),
        host,
    })
}

struct Session<'a> {
    platform: Platform,
    paths: &'a Paths,
    old: Snapshot,
    settings: Settings,
    live: Policy,
    active_rev: Option<String>,
}

impl Session<'_> {
    fn verify(&self) -> Result<()> {
        let mode = self.old.specialisation.as_deref();
        let expected = selected(&self.old.boot, mode)?;
        ensure!(
            expected == self.old.active,
            "Running {} differs from profile {}",
            self.old.active.display(),
            expected.display()
        );
        if self.platform == Platform::Darwin {
            darwin::verify(self.paths, &expected)?;
        }
        self.live.check(Phase::Verify, mode, false)?;
        self.old.unchanged(self.paths)
    }

    fn prepare(
        &self,
        base: PathBuf,
        number: Option<u64>,
        commit: Option<&str>,
    ) -> Result<(Candidate, Policy)> {
        let target = selected(&base, self.old.specialisation.as_deref())?;
        let candidate = Candidate {
            base,
            target,
            generation: number,
        };
        let policy = Policy::load(&candidate.target)?.unwrap_or_default();
        if let Some(expected) = commit
            && let Some(actual) = revision(&candidate.target, Some(&policy))?
        {
            ensure!(
                actual == expected,
                "Candidate declares {actual}, expected {expected}. Check system.configurationRevision."
            );
        }
        match self.platform {
            Platform::Darwin => darwin::preflight(self.paths, &self.old, &candidate, &policy)?,
            Platform::Linux => ensure!(
                candidate
                    .target
                    .join("bin/switch-to-configuration")
                    .is_file(),
                "Missing NixOS switch-to-configuration"
            ),
        }
        for path in &policy.required_paths {
            ensure!(
                path.try_exists()?,
                "Missing prerequisite: {}",
                path.display()
            );
        }
        println!(
            "Preflight passed. Candidate: {}",
            candidate.target.display()
        );
        Ok((candidate, policy))
    }

    fn prebuild(&self, repo: &Repository) -> Result<()> {
        let state = &self.paths.state;
        let mut label = format!("origin/{}", repo.branch);
        let link = state.join("candidate");
        let build = (|| -> Result<bool> {
            let commit = repo.resolve()?;
            if self.active_rev.as_ref() == Some(&commit) {
                for path in [state.join("notification"), link] {
                    if path.is_symlink() || path.try_exists()? {
                        fs::remove_file(path)?;
                    }
                }
                return Ok(false);
            }
            label = commit.chars().take(12).collect();
            self.prepare(
                repo.build(self.platform, &commit, &link)?,
                None,
                Some(&commit),
            )?;
            Ok(true)
        })();
        if self.platform == Platform::Darwin {
            let command = self.settings.command.as_deref().unwrap_or("trix");
            let notice = match &build {
                Ok(false) => return Ok(()),
                Ok(true) => format!("{label} ready. Review with {command} switch."),
                Err(error) => {
                    eprintln!("{error:#}");
                    format!("{label} failed. Run {command} preview for details.")
                }
            };
            darwin::notify(state, &notice)?;
        }
        build.map(|_| ())
    }

    fn review(
        &self,
        new: &Candidate,
        policy: &Policy,
        details: bool,
        apply: Option<bool>,
    ) -> Result<()> {
        run(Command::new("nix")
            .args(["store", "diff-closures"])
            .arg(&self.old.active)
            .arg(&new.target))?;
        if self.platform == Platform::Linux {
            nixos::review(
                &self.old,
                new,
                details,
                apply.is_some(),
                apply.unwrap_or(false),
            )?;
        }
        let Some(stateful) = apply else { return Ok(()) };
        let mode = self.old.specialisation.as_deref();
        if new.generation.is_none()
            && new.target == self.old.active
            && new.base == self.old.boot
            && self.verify().is_ok()
        {
            println!("Already active and verified.");
            return Ok(());
        }
        if self.platform == Platform::Linux {
            self.live.check(Phase::Baseline, mode, false)?;
        } else {
            ensure!(!stateful, "--stateful is a NixOS option");
            println!(
                "Rollback cannot undo mutable data, application installs or external side effects."
            );
        }
        print!("Activate this exact generation? [y/N] ");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        ensure!(
            answer.trim().eq_ignore_ascii_case("y"),
            "Cancelled before activation."
        );
        match self.platform {
            Platform::Linux => nixos::activate(self.paths, &self.old, new, stateful)?,
            Platform::Darwin => {
                let result = (|| -> Result<()> {
                    policy.check(Phase::Guard, mode, false)?;
                    darwin::activate(self.paths, &self.old, new)?;
                    darwin::verify(self.paths, &new.target)?;
                    policy.check(Phase::Verify, mode, false)
                })();
                result.with_context(|| format!("Switch incomplete. Inspect status. To reselect the previous profile: sudo darwin-rebuild --switch-generation {}", self.old.number))?;
            }
        }
        println!("Verified: {}", new.target.display());
        Ok(())
    }

    fn dispatch(&self, cli: &Cli) -> Result<()> {
        println!(
            "Running: {}   Profile generation: {}   Mode: {}",
            self.active_rev.as_deref().unwrap_or("unknown"),
            self.old.number,
            self.old.specialisation.as_deref().unwrap_or("default")
        );
        match cli.action {
            Action::Verify => {
                self.verify()?;
                println!("Verified: {}", self.old.active.display());
            }
            Action::History => history(self.paths, &self.old)?,
            Action::Rollback { stateful } => {
                let number = retained(self.paths)?
                    .into_iter()
                    .find(|id| *id < self.old.number)
                    .context("No previous system generation retained")?;
                let (new, policy) =
                    self.prepare(generation(self.paths, number)?, Some(number), None)?;
                println!("Rollback to generation {number}");
                self.review(&new, &policy, true, Some(stateful))?;
            }
            Action::Prebuild => self.prebuild(&repository(cli, &self.settings, self.platform)?)?,
            Action::Status => {
                match self.verify() {
                    Ok(()) => println!("Drift: none detected"),
                    Err(error) => println!("Drift: {error:#}"),
                }
                if let Some(hook) = &self.settings.status_command {
                    run(&mut Command::new(hook))?;
                }
                let repo = repository(cli, &self.settings, self.platform)?;
                repo.describe(&repo.resolve()?, self.active_rev.as_deref())?;
            }
            Action::Preview { .. } | Action::Switch { .. } => {
                let repo = repository(cli, &self.settings, self.platform)?;
                let commit = repo.resolve()?;
                repo.describe(&commit, self.active_rev.as_deref())?;
                let apply = if let Action::Switch { stateful } = cli.action {
                    Some(stateful)
                } else {
                    None
                };
                let details =
                    apply.is_some() || matches!(cli.action, Action::Preview { details: true });
                if let Some(hook) = &self.settings.preview_command {
                    run(Command::new(hook)
                        .arg(&repo.path)
                        .arg(&commit)
                        .arg(details.to_string()))?;
                }
                let base =
                    repo.build(self.platform, &commit, &self.paths.state.join("candidate"))?;
                let (new, policy) = self.prepare(base, None, Some(&commit))?;
                self.review(&new, &policy, details, apply)?;
            }
            Action::Activate(_) => bail!("The activation worker must run separately"),
        }
        Ok(())
    }
}

fn execute(cli: Cli, mut paths: Paths, platform: Platform) -> Result<()> {
    if let Action::Activate(worker) = cli.action {
        ensure!(platform == Platform::Linux, "NixOS worker requires Linux");
        return worker.execute(&paths);
    }
    let mut settings = match env::var_os("TRIX_CONFIG") {
        Some(path) => read_json(Path::new(&path))?,
        None => Settings::default(),
    };
    paths.state =
        PathBuf::from(env::var_os("HOME").context("HOME not set")?).join(".local/state/trix");
    fs::create_dir_all(&paths.state)?;
    let lock = File::options()
        .create(true)
        .append(true)
        .open(paths.state.join("lock"))?;
    lock.try_lock()
        .context("Another deployment is in progress. Retry when it finishes.")?;
    let old = Snapshot::capture(&paths)?;
    let installed = Policy::load(&old.active)?;
    let mut active_rev = revision(&old.active, installed.as_ref())?;
    let version = old.active.join("sw/bin/nixos-version");
    if active_rev.is_none() && platform == Platform::Linux && version.is_file() {
        active_rev = Some(output(
            Command::new(version).arg("--configuration-revision"),
        )?);
    }
    let live = installed.unwrap_or_else(|| std::mem::take(&mut settings.policy));
    Session {
        platform,
        paths: &paths,
        old,
        settings,
        live,
        active_rev,
    }
    .dispatch(&cli)
}

fn main() -> Result<()> {
    let platform = if cfg!(target_os = "macos") {
        Platform::Darwin
    } else {
        Platform::Linux
    };
    execute(Cli::parse(), Paths::new(Path::new("/")), platform)
}

// Run the same CLI against disposable profiles. Production binaries cannot
// redirect privileged path lookups via environment variables.
#[cfg(test)]
#[test]
fn entrypoint() -> Result<()> {
    if let Some(root) = env::var_os("TRIX_TEST_ROOT") {
        let args: Vec<String> = serde_json::from_str(&env::var("TRIX_TEST_ARGS")?)?;
        let platform = match env::var("TRIX_TEST_OS")?.as_str() {
            "darwin" => Platform::Darwin,
            "linux" => Platform::Linux,
            other => bail!("invalid platform {other}"),
        };
        let cli = Cli::parse_from(std::iter::once("trix".to_owned()).chain(args));
        if let Err(error) = execute(cli, Paths::new(Path::new(&root)), platform) {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
    } else {
        for suite in ["tests/darwin.py", "tests/nixos.py"] {
            run(Command::new("python3").arg(suite).arg(env::current_exe()?))?;
        }
    }
    Ok(())
}
