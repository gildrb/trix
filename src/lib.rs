mod cli;
mod darwin;
mod generation;
mod nixos;
mod policy;
mod report;
mod source;
mod terminal;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::env;
use std::fs::{self, File};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use cli::{Action, Cli};
use generation::{Candidate, Snapshot, generation, history, retained, revision, selected};
use policy::{Phase, Policy, Rollback};
use report::{Blocked, Report, list};
use source::{Repository, Source, SourceInfo};
use terminal::{Stream, clean};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Darwin,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    repository: Option<PathBuf>,
    command: Option<String>,
    branch: Option<String>,
    host: Option<String>,
    source: Source,
    impure: bool,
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

#[derive(Debug)]
struct Submitted(String);

impl std::fmt::Display for Submitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Could not confirm the outcome of {}. Inspect the journal before retrying",
            self.0
        )
    }
}

fn sudo(interactive: bool) -> Command {
    let mut command = Command::new("sudo");
    if !interactive {
        command.arg("-n");
    }
    command
}

// Only the detached worker inherits streams. User-facing children cannot write
// results, credential-bearing diagnostics or cursor controls into the CLI protocol.
fn journal(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("starting {:?}", command.get_program()))?;
    ensure!(status.success(), "{:?}: {status}", command.get_program());
    Ok(())
}

fn capture(command: &mut Command) -> Result<std::process::Output> {
    let result = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_SSH_COMMAND",
            env::var_os("GIT_SSH_COMMAND").unwrap_or_else(|| "ssh -o BatchMode=yes".into()),
        )
        .env("NO_COLOR", "1")
        .output()
        .with_context(|| format!("starting {:?}", command.get_program()))?;
    if !result.status.success() {
        if command.get_program() == "sudo"
            && String::from_utf8_lossy(&result.stderr).contains("a password is required")
        {
            bail!("sudo requires authentication. Run sudo -v in this terminal first.");
        }
        bail!("{:?} failed ({})", command.get_program(), result.status);
    }
    Ok(result)
}

fn run(command: &mut Command) -> Result<()> {
    capture(command.stdout(Stdio::null()))?;
    Ok(())
}

fn output(command: &mut Command) -> Result<String> {
    let mut text = String::from_utf8(capture(command)?.stdout)?;
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    Ok(text)
}

fn transcript(command: &mut Command) -> Result<String> {
    let result = capture(command)?;
    Ok([result.stdout, result.stderr]
        .iter()
        .flat_map(|bytes| bytes.split(|byte| *byte == b'\n'))
        .filter(|line| !line.is_empty())
        .map(|line| clean(&String::from_utf8_lossy(line)))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn repository(cli: &Cli, settings: &mut Settings, platform: Platform) -> Result<Repository> {
    let host = match cli.host.clone().or(settings.host.take()) {
        Some(host) => host,
        None => match platform {
            Platform::Darwin => output(Command::new("scutil").args(["--get", "LocalHostName"]))?,
            Platform::Linux => fs::read_to_string("/proc/sys/kernel/hostname")?
                .trim()
                .to_owned(),
        },
    };
    check_name(&host)?;
    let default = match platform {
        Platform::Darwin => "/etc/nix-darwin",
        Platform::Linux => "/etc/nixos",
    };
    let path = cli
        .repo
        .clone()
        .or(settings.repository.take())
        .unwrap_or_else(|| default.into());
    let branch = cli
        .branch
        .clone()
        .or(settings.branch.take())
        .unwrap_or_else(|| "main".into());
    ensure!(
        !path.as_os_str().is_empty() && !branch.is_empty(),
        "Repository and branch cannot be empty"
    );
    Ok(Repository {
        path,
        branch,
        source: cli.source.unwrap_or(settings.source),
        impure: settings.impure,
        host,
    })
}

struct Session {
    platform: Platform,
    paths: Paths,
    old: Snapshot,
    settings: Settings,
    repo: Repository,
    live: Policy,
    active_rev: Option<String>,
}

struct Plan {
    candidate: Candidate,
    policy: Policy,
    revision: Option<String>,
}

impl Session {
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
            darwin::verify(&self.paths, &expected)?;
        }
        self.live.check(Phase::Verify, mode, false)?;
        self.old.unchanged(&self.paths)
    }

    fn prepare(&self, base: PathBuf, number: Option<u64>, commit: Option<&str>) -> Result<Plan> {
        let target = selected(&base, self.old.specialisation.as_deref())?;
        let candidate = Candidate {
            base,
            target,
            generation: number,
        };
        let policy = Policy::load(&candidate.target)?.unwrap_or_default();
        let declared = revision(&candidate.target, Some(&policy))?;
        if let (Some(expected), Some(actual)) = (commit, &declared) {
            ensure!(
                actual == expected,
                "Candidate declares {actual}, expected {expected}. Check system.configurationRevision."
            );
        }
        match self.platform {
            Platform::Darwin => darwin::preflight(&self.paths, &self.old, &candidate, &policy)?,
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
        Ok(Plan {
            candidate,
            policy,
            revision: declared.or_else(|| commit.map(str::to_owned)),
        })
    }

    fn deployment(&self, number: Option<u64>, revision: Option<&str>, path: &Path) -> Value {
        json!({"host":self.repo.host,"generation":number,"revision":revision,"mode":self.old.specialisation.as_deref().unwrap_or("default"),"path":path})
    }

    fn current(&self) -> Value {
        self.deployment(
            Some(self.old.number),
            self.active_rev.as_deref(),
            &self.old.active,
        )
    }

    fn context(&self, stream: Stream) -> String {
        let mode = self.old.specialisation.as_deref().unwrap_or("default");
        let host = format!(
            "{} · {mode} · generation {}",
            self.repo.host, self.old.number
        );
        format!(
            "{}\n{}",
            stream.row("Host", &host),
            stream.row("Running", self.active_rev.as_deref().unwrap_or("unknown"))
        )
    }

    fn source(&self, commit: &str) -> Value {
        let kind = match self.repo.source {
            Source::Origin => "origin",
            Source::Checkout => "checkout",
        };
        json!({"kind":kind,"branch":self.repo.branch,"revision":commit,"repository":self.repo.path})
    }

    fn source_rows(
        &self,
        stream: Stream,
        commit: &str,
        info: &SourceInfo,
        details: bool,
    ) -> Vec<String> {
        let name = match self.repo.source {
            Source::Origin => format!("origin/{}", self.repo.branch),
            Source::Checkout => "local HEAD".into(),
        };
        let mut rows = vec![stream.row("Repository", &self.repo.path.display().to_string())];
        if Some(commit) == self.active_rev.as_deref() {
            rows.push(stream.row("Source", &format!("{name} matches running revision")));
        } else {
            rows.push(stream.row("Source", &name));
            rows.push(stream.row("Revision", commit));
        }
        if info.checkout != commit && self.active_rev.as_ref() != Some(&info.checkout) {
            rows.push(stream.row("Checkout", &info.checkout));
        }
        if matches!(self.repo.source, Source::Checkout) && info.upstream.as_deref() != Some(commit)
        {
            rows.push(stream.row(
                "Last fetched",
                info.upstream.as_deref().unwrap_or("unknown"),
            ));
        }
        if !info.dirty.is_empty() {
            rows.push(stream.row(
                "Local edits",
                &format!("{} dirty, excluded from the build", info.dirty.len()),
            ));
            if details {
                rows.push(list(stream, "Files", &info.dirty, true));
            }
        }
        match &info.commits {
            Some(commits) if !commits.is_empty() => {
                rows.push(stream.row(
                    "Commit delta",
                    &(commits.len() + info.remaining).to_string(),
                ));
                if details {
                    rows.push(list(stream, "< live, > new", commits, true));
                }
            }
            None => rows.push(stream.row("Commits", "Running history unavailable")),
            Some(_) => {}
        }
        rows
    }

    fn prebuild(&self, ui: &mut Report) -> Result<Value> {
        let state = &self.paths.state;
        let link = state.join("candidate");
        let mut label = self.repo.host.clone();
        let build = (|| -> Result<_> {
            let commit = self.repo.resolve()?;
            if self.active_rev.as_ref() == Some(&commit) {
                for path in [state.join("notification"), link] {
                    if path.is_symlink() || path.try_exists()? {
                        fs::remove_file(path)?;
                    }
                }
                return Ok((commit, None));
            }
            label = commit.chars().take(12).collect();
            ui.progress(&format!("Building {} at {commit}", self.repo.host));
            let base = self.repo.build(self.platform, &commit, &link)?;
            let plan = self.prepare(base, None, Some(&commit))?;
            Ok((commit, Some(plan)))
        })();
        if self.platform == Platform::Darwin {
            let notice = match &build {
                Ok((_, None)) => None,
                Ok((_, Some(_))) => Some(format!(
                    "{label} ready. Review with {} preview.",
                    ui.command
                )),
                Err(_) => Some(format!(
                    "{label} failed. Run {} preview for details.",
                    ui.command
                )),
            };
            if let Some(message) = notice {
                darwin::notify(state, &message)
                    .context("Could not send the prebuild notification")?;
            }
        }
        let (commit, plan) = build?;
        let (deployment, outcome) = if let Some(plan) = plan {
            ui.next = Some(ui.suggest("preview", &[]));
            ui.receipt("Prepared", &self.repo.host, None, &plan.candidate.target);
            (
                self.deployment(None, Some(&commit), &plan.candidate.target),
                "staged",
            )
        } else {
            ui.receipt(
                "Unchanged",
                &self.repo.host,
                Some(self.old.number),
                &self.old.active,
            );
            (self.current(), "unchanged")
        };
        Ok(json!({"deployment":deployment,"outcome":outcome,"source":self.source(&commit)}))
    }

    fn inspect(&self, ui: &mut Report) -> Result<Value> {
        let out = ui.terminal.out;
        match ui.cli.action {
            Action::History => {
                let rows = history(&self.paths, &self.old)?;
                if !ui.cli.json {
                    if io::stdout().is_terminal() {
                        for row in &rows {
                            let label = if row.selected {
                                "Selected"
                            } else {
                                "Generation"
                            };
                            println!(
                                "{}\n{}\n{}",
                                out.row(label, &row.generation.to_string()),
                                out.row("Revision", row.revision.as_deref().unwrap_or("unknown")),
                                out.row("Path", &row.path.display().to_string())
                            );
                        }
                    } else {
                        println!("Generation\tRevision\tPath\tSelected");
                        for row in &rows {
                            println!(
                                "{}\t{}\t{}\t{}",
                                row.generation,
                                clean(row.revision.as_deref().unwrap_or("unknown")),
                                row.path.display(),
                                row.selected
                            );
                        }
                    }
                }
                Ok(json!({"generations":rows,"pagination":{"next":null}}))
            }
            Action::Verify => {
                ui.next = Some(ui.suggest("status", &[]));
                self.verify()?;
                ui.next = None;
                if !ui.cli.json {
                    println!(
                        "{}\n{}",
                        out.success("Verified", &self.repo.host),
                        out.row("Generation", &self.old.number.to_string())
                    );
                }
                Ok(
                    json!({"deployment":self.current(),"checks":{"healthy":true},"outcome":"verified"}),
                )
            }
            Action::Status { details } => {
                let drift = self
                    .verify()
                    .err()
                    .map(|error| clean(&format!("{error:#}")));
                let extra = self
                    .settings
                    .status_command
                    .as_ref()
                    .map(|hook| {
                        transcript(Command::new(hook).env("TRIX_DETAILS", details.to_string()))
                    })
                    .transpose()?;
                let commit = self.repo.resolve()?;
                let info = self
                    .repo
                    .describe(&commit, self.active_rev.as_deref(), details)?;
                let mut source = self.source(&commit);
                source["comparison"] = json!(info);
                if !ui.cli.json {
                    let mut rows = vec![self.context(out)];
                    rows.extend(self.source_rows(out, &commit, &info, details));
                    rows.push(out.row("Drift", drift.as_deref().unwrap_or("None detected")));
                    if let Some(text) = &extra {
                        rows.extend(text.lines().map(|line| out.progress(line)));
                    }
                    println!("{}", rows.join("\n"));
                }
                let outcome = if drift.is_some() {
                    ui.next = Some(ui.suggest("verify", &[]));
                    "drifted"
                } else if self.active_rev.as_ref() != Some(&commit) {
                    ui.next = Some(ui.suggest("preview", &[]));
                    "compared"
                } else {
                    "unchanged"
                };
                Ok(
                    json!({"deployment":self.current(),"source":source,"outcome":outcome,"checks":{"healthy":drift.is_none(),"failure":drift},"details":extra}),
                )
            }
            _ => unreachable!("only read operations reach inspect"),
        }
    }

    fn review(&self, ui: &mut Report) -> Result<Value> {
        if self.platform == Platform::Darwin {
            ensure!(
                !matches!(
                    ui.cli.action,
                    Action::Switch { stateful: true, .. } | Action::Rollback { stateful: true, .. }
                ),
                "--stateful only applies to NixOS"
            );
        }
        let preview = matches!(ui.cli.action, Action::Preview { .. });
        let stream = if preview {
            ui.terminal.out
        } else {
            ui.terminal.err
        };
        let mut rows = vec![self.context(stream)];
        let mut source = None;
        let mut host_report = None;
        let (plan, yes, stateful) = match ui.cli.action {
            Action::Rollback {
                generation: requested,
                yes,
                stateful,
                ..
            } => {
                ui.next = Some(ui.suggest("history", &[]));
                let id = match requested {
                    Some(id) => id,
                    None if !ui.interactive || yes => bail!(Blocked::Generation),
                    None => retained(&self.paths)?
                        .into_iter()
                        .find(|id| *id < self.old.number)
                        .context("No preceding generation retained")?,
                };
                ensure!(
                    id < self.old.number,
                    "Choose a generation older than {}",
                    self.old.number
                );
                rows.push(stream.row("Roll back to", &format!("Generation {id}")));
                let plan = self.prepare(generation(&self.paths, id)?, Some(id), None)?;
                if let Some(rev) = &plan.revision {
                    rows.push(stream.row("Revision", rev));
                }
                (plan, yes, stateful)
            }
            Action::Preview { .. } | Action::Switch { .. } => {
                let (yes, stateful) = if let Action::Switch { yes, stateful, .. } = ui.cli.action {
                    (yes, stateful)
                } else {
                    (false, false)
                };
                let commit = self.repo.resolve().with_context(|| {
                    format!(
                        "Resolving {} in {}",
                        self.repo.host,
                        self.repo.path.display()
                    )
                })?;
                let info = self
                    .repo
                    .describe(&commit, self.active_rev.as_deref(), ui.details)?;
                if !ui.cli.json {
                    rows.extend(self.source_rows(stream, &commit, &info, ui.details));
                }
                let mut data = self.source(&commit);
                data["comparison"] = json!(info);
                source = Some(data);
                if let Some(hook) = &self.settings.preview_command {
                    host_report = Some(transcript(
                        Command::new(hook)
                            .arg(&self.repo.path)
                            .arg(&commit)
                            .arg(ui.details.to_string()),
                    )?);
                }
                ui.progress(&format!("Building {}", self.repo.host));
                let base = self
                    .repo
                    .build(self.platform, &commit, &self.paths.state.join("candidate"))
                    .with_context(|| format!("Building {} at {commit}", self.repo.host))?;
                (self.prepare(base, None, Some(&commit))?, yes, stateful)
            }
            _ => unreachable!("only review operations reach review"),
        };
        ui.next = None;
        let new = &plan.candidate;
        if let Action::Switch {
            expected: Some(expected),
            ..
        } = &ui.cli.action
            && expected != &new.target
        {
            ui.next = Some(ui.suggest("preview", &[]));
            bail!(Blocked::Changed);
        }
        let candidate = self.deployment(new.generation, plan.revision.as_deref(), &new.target);
        let same =
            new.target == self.old.active && new.base == self.old.boot && new.generation.is_none();
        let closures = output(
            Command::new("nix")
                .args(["store", "diff-closures"])
                .arg(&self.old.active)
                .arg(&new.target),
        )?
        .lines()
        .map(clean)
        .collect::<Vec<_>>();
        let units = match self.platform {
            Platform::Linux => Some(nixos::review(&self.old, new)?),
            Platform::Darwin => None,
        };
        let protected = units
            .as_ref()
            .is_some_and(|units| !units.stateful.is_empty());
        let dry = if preview && ui.details && self.platform == Platform::Linux {
            ui.progress(&format!(
                "Running privileged dry activation for {} at {}",
                self.repo.host,
                new.target.display()
            ));
            Some(nixos::dry_activate(&new.target, ui.interactive)?)
        } else {
            None
        };
        let changes = json!({"candidate":candidate,"closures":closures,"units":units,"hostReport":host_report,"dryActivation":dry});
        if !ui.cli.json {
            if !same || ui.details {
                rows.push(stream.row("Store path", &new.target.display().to_string()));
            }
            if let Some(text) = host_report
                && (!same || ui.details)
            {
                rows.extend(text.lines().map(|line| stream.progress(line)));
            }
            if !closures.is_empty() {
                rows.push(list(stream, "Closure", &closures, ui.details));
            }
            if let Some(units) = &units {
                for (label, items) in [
                    ("System units", &units.system),
                    ("User units", &units.user),
                    ("Stateful units", &units.stateful),
                ] {
                    if !items.is_empty() {
                        rows.push(list(stream, label, items, ui.details));
                    }
                }
                if !same {
                    rows.push(stream.row(
                        "On failure",
                        if protected || units.manual {
                            "Manual recovery"
                        } else {
                            "Restore and verify the previous system"
                        },
                    ));
                    let boot = if units.install_bootloader {
                        "Update boot profile and install bootloader"
                    } else {
                        "Update boot profile"
                    };
                    rows.push(stream.row("After trial", boot));
                }
            } else if !same {
                rows.push(
                    stream
                        .progress("Rollback cannot undo changes to mutable files or applications."),
                );
            }
            if let Some(text) = dry {
                rows.extend(text.lines().map(|line| stream.progress(line)));
            }
            if preview {
                println!("{}", rows.join("\n"));
            } else {
                eprintln!("{}", rows.join("\n"));
            }
        }
        let mut doc = json!({"deployment":self.current(),"changes":changes,"outcome":if same{"unchanged"}else{"planned"}});
        if let Some(source) = source {
            doc["source"] = source;
        }
        if protected {
            ui.warn(
                "stateful_changes",
                "These changes may migrate data. Back up first. No automatic downgrade.",
            );
        }
        if preview {
            if same {
                if !ui.cli.json {
                    println!("{}", stream.row("Changes", "None. Already active."));
                }
            } else if protected {
                ui.next = Some(ui.suggest("preview", &["--details"]));
            } else {
                ui.next = Some(ui.suggest("switch", &[]));
            }
            return Ok(doc);
        }
        if same {
            match self.verify() {
                Ok(()) => {
                    ui.receipt(
                        "Unchanged",
                        &self.repo.host,
                        Some(self.old.number),
                        &self.old.active,
                    );
                    ui.next = Some(ui.suggest("verify", &[]));
                    return Ok(doc);
                }
                Err(error) => ui.warn(
                    "drift",
                    &format!("The selected system is active but failed verification: {error:#}"),
                ),
            }
        }
        ui.effects = doc.get_mut("changes").map(Value::take);
        if protected && !stateful {
            ui.next = Some(ui.suggest(
                if new.generation.is_some() {
                    "history"
                } else {
                    "preview"
                },
                &[],
            ));
            bail!(Blocked::Stateful);
        }
        let mode = self.old.specialisation.as_deref();
        if self.platform == Platform::Linux {
            ui.next = Some(ui.suggest("verify", &[]));
            self.live.check(Phase::Baseline, mode, false)?;
            ui.next = None;
        }
        let question = match new.generation {
            Some(id) => format!("Roll back {} to generation {id}? (y/N)", self.repo.host),
            None => format!("Switch {} to the reviewed system? (y/N)", self.repo.host),
        };
        ui.confirm(&question, yes, new, stateful)?;
        ui.next = Some(ui.suggest("status", &[]));
        let activation = match units {
            Some(unit) => {
                ui.progress(&format!("Testing {} with {}", self.repo.host, unit.service));
                nixos::activate(&self.paths, &self.old, new, stateful, ui.interactive)
            }
            None => {
                plan.policy.check(Phase::Guard, mode, false)?;
                ui.progress(&format!("Activating {}", self.repo.host));
                darwin::activate(&self.paths, &self.old, new, ui.interactive)
                    .and_then(|()| darwin::verify(&self.paths, &new.target))
                    .and_then(|()| plan.policy.check(Phase::Verify, mode, false))
            }
        };
        let observed = Snapshot::capture(&self.paths);
        if let Err(error) = activation {
            if let Ok(current) = &observed
                && current != &self.old
            {
                ui.partial = true;
                return Err(error.context(format!(
                    "Activation incomplete. Profile generation {}, running {}",
                    current.number,
                    current.active.display()
                )));
            }
            return Err(error);
        }
        let current =
            observed.context("Activation finished but the resulting profile is unavailable")?;
        ensure!(
            current.active == new.target && current.boot == new.base,
            "The active system changed after verification"
        );
        let (verb, outcome) = if new.generation.is_some() {
            ("Rolled back", "rolled_back")
        } else {
            ("Switched", "switched")
        };
        doc["outcome"] = json!(outcome);
        doc["deployment"] = self.deployment(
            Some(current.number),
            plan.revision.as_deref(),
            &current.active,
        );
        if let Some(changes) = ui.effects.take() {
            doc["changes"] = changes;
        }
        ui.receipt(verb, &self.repo.host, Some(current.number), &current.active);
        ui.next = Some(ui.suggest("verify", &[]));
        Ok(doc)
    }
}

fn execute(ui: &mut Report, mut paths: Paths, platform: Platform) -> Result<Value> {
    let mut settings = match env::var_os("TRIX_CONFIG") {
        Some(path) => read_json(Path::new(&path))?,
        None => Settings::default(),
    };
    if let Some(command) = settings.command.take() {
        ui.command = command;
    }
    let repo = repository(ui.cli, &mut settings, platform)?;
    let modifying = matches!(
        ui.cli.action,
        Action::Switch { .. } | Action::Rollback { .. } | Action::Prebuild | Action::Preview { .. }
    );
    let _lock = if modifying {
        paths.state =
            PathBuf::from(env::var_os("HOME").context("HOME not set")?).join(".local/state/trix");
        fs::create_dir_all(&paths.state)?;
        let lock = File::options()
            .create(true)
            .append(true)
            .open(paths.state.join("lock"))?;
        lock.try_lock()
            .context("Another deployment is in progress. Wait for it to finish.")?;
        Some(lock)
    } else {
        None
    };
    let old = Snapshot::capture(&paths)?;
    let installed = Policy::load(&old.active)?;
    let mut active_rev = revision(&old.active, installed.as_ref())?;
    let version = old.active.join("sw/bin/nixos-version");
    if active_rev.is_none() && platform == Platform::Linux && version.is_file() {
        active_rev = Some(output(
            Command::new(version).arg("--configuration-revision"),
        )?);
    }
    if ui.cli.debug {
        eprintln!(
            "{}",
            ui.terminal
                .err
                .row("Active profile", &old.boot.display().to_string())
        );
    }
    let live = installed.unwrap_or_else(|| std::mem::take(&mut settings.policy));
    let session = Session {
        platform,
        paths,
        old,
        settings,
        repo,
        live,
        active_rev,
    };
    match ui.cli.action {
        Action::History | Action::Status { .. } | Action::Verify => session.inspect(ui),
        Action::Switch { .. } | Action::Preview { .. } | Action::Rollback { .. } => {
            session.review(ui)
        }
        Action::Prebuild => session.prebuild(ui),
        Action::Activate(_) => unreachable!("worker runs outside the client"),
    }
}

pub fn start(root: &Path, platform: Platform) -> u8 {
    let cli = match cli::parse(env::args_os()) {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    let paths = Paths::new(root);
    if let Action::Activate(worker) = cli.action {
        if platform != Platform::Linux {
            eprintln!("NixOS worker requires Linux");
            return 1;
        }
        return match worker.execute(&paths) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error:#}");
                1
            }
        };
    }
    let mut ui = Report::new(&cli);
    let machine = cli.json;
    let mutation = matches!(cli.action, Action::Switch { .. } | Action::Rollback { .. });
    let result = ctrlc::set_handler(move || {
        let message = if mutation {
            "Canceled the local wait. Activation may still be running. Check status before retrying."
        } else {
            "Canceled."
        };
        if machine {
            let remote = if mutation { "unknown" } else { "none" };
            eprintln!("{}", json!({
                "reason": "canceled", "status": "error", "message": message,
                "data": {"remote": remote}
            }));
        } else {
            eprintln!("\n{message}");
        }
        std::process::exit(130);
    })
    .context("Installing cancellation handler")
    .and_then(|()| execute(&mut ui, paths, platform));
    ui.finish(result)
}
