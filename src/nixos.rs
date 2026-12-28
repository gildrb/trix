use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::{Candidate, Paths, Phase, Policy, Rollback, Snapshot, generation, run, selected};

struct Policies {
    previous: Option<Policy>,
    target: Policy,
}

impl Policies {
    fn load(active: &Path, target: &Path) -> Result<Self> {
        let previous = Policy::load(active)?;
        let target = Policy::load(target)?;
        if let (Some(old), Some(new)) = (&previous, &target) {
            ensure!(
                old.activation_name == new.activation_name,
                "Keep activationName stable across generations to share the activation lock"
            );
        }
        Ok(Self {
            previous,
            target: target.unwrap_or_default(),
        })
    }

    fn previous(&self) -> &Policy {
        self.previous.as_ref().unwrap_or(&self.target)
    }

    fn manual(&self) -> bool {
        self.target.rollback == Rollback::Manual || self.previous().rollback == Rollback::Manual
    }

    fn migrations(&self, active: &Path, target: &Path, show_units: bool) -> Result<Vec<String>> {
        let before = active.join("etc/systemd");
        let after = target.join("etc/systemd");
        let mut protected = BTreeSet::new();
        for policy in self.previous.iter().chain([&self.target]) {
            for unit in &policy.stateful_units {
                ensure!(
                    matches!(unit.split_once('/'), Some(("system" | "user", name)) if is_unit(name) && !name.contains('/')),
                    "Invalid stateful unit: {unit}"
                );
                protected.insert(unit.as_str());
            }
        }
        let mut migrations = Vec::new();
        for scope in ["system", "user"] {
            let prefix = format!("{scope}/");
            let mut names: BTreeSet<String> = protected
                .iter()
                .filter_map(|unit| unit.strip_prefix(&prefix).map(str::to_owned))
                .collect();
            if show_units {
                for root in [&before, &after] {
                    for entry in entries(&root.join(scope))? {
                        let file = entry?.file_name();
                        let name = file.to_str().context("Invalid systemd unit name")?;
                        let name = name.strip_suffix(".d").unwrap_or(name);
                        if is_unit(name) {
                            names.insert(name.to_owned());
                        }
                    }
                }
            }
            let mut changed = Vec::new();
            for name in names {
                let unit = format!("{scope}/{name}");
                if unit_changed(&before, &after, &unit)
                    .with_context(|| format!("Comparing {unit}"))?
                {
                    if protected.contains(unit.as_str()) {
                        migrations.push(unit);
                    }
                    if show_units {
                        changed.push(name);
                    }
                }
            }
            if show_units {
                println!("Changed {scope} units: {}", changed.join(", "));
            }
        }
        Ok(migrations)
    }
}

fn is_unit(name: &str) -> bool {
    matches!(
        name.rsplit_once('.'),
        Some((
            _,
            "service"
                | "timer"
                | "mount"
                | "automount"
                | "socket"
                | "target"
                | "device"
                | "swap"
                | "path"
                | "slice"
                | "scope"
        ))
    )
}

fn entries(dir: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(entries.into_iter().flatten())
}

#[derive(PartialEq)]
enum UnitFile {
    Missing,
    Link(PathBuf),
    Regular(Vec<u8>),
}

fn unit_file(path: &Path) -> Result<UnitFile> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(UnitFile::Missing),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_symlink() {
        let link = path.read_link()?;
        if link.is_relative() {
            match path.canonicalize() {
                Ok(resolved) => return Ok(UnitFile::Link(resolved)),
                Err(error) if error.kind() == ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        return Ok(UnitFile::Link(link));
    }
    ensure!(
        metadata.is_file(),
        "Not a regular unit file: {}",
        path.display()
    );
    Ok(UnitFile::Regular(fs::read(path)?))
}

fn unit_changed(before: &Path, after: &Path, unit: &str) -> Result<bool> {
    if unit_file(&before.join(unit))? != unit_file(&after.join(unit))? {
        return Ok(true);
    }
    // NixOS can override a packaged unit entirely through drop-ins.
    let drop_ins = format!("{unit}.d");
    let before = before.join(&drop_ins);
    let after = after.join(drop_ins);
    let mut files = BTreeSet::new();
    for entry in entries(&before)?.chain(entries(&after)?) {
        let file = entry?.file_name();
        if Path::new(&file)
            .extension()
            .is_some_and(|ext| ext == "conf")
        {
            files.insert(file);
        }
    }
    for file in files {
        if unit_file(&before.join(&file))? != unit_file(&after.join(file))? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn review(
    old: &Snapshot,
    new: &Candidate,
    details: bool,
    applying: bool,
    stateful: bool,
) -> Result<()> {
    let policies = Policies::load(&old.active, &new.target)?;
    let migrations = policies.migrations(&old.active, &new.target, true)?;
    if !migrations.is_empty() {
        println!(
            "Stateful changes; no automatic downgrade: {}",
            migrations.join(", ")
        );
        ensure!(
            !applying || stateful,
            "Review migrations and backups first. Use --stateful for a supervised upgrade."
        );
    } else if policies.manual() {
        println!("Manual recovery policy: no automatic downgrade on trial failure.");
    }
    if details && !applying {
        dry_activate(&new.target)?;
    }
    Ok(())
}

pub(crate) fn activate(
    paths: &Paths,
    old: &Snapshot,
    new: &Candidate,
    stateful: bool,
) -> Result<()> {
    // Applying a candidate gets here only after confirmation, unlike preview --details.
    old.unchanged(paths)?;
    dry_activate(&new.target)?;
    let policies = Policies::load(&old.active, &new.target)?;
    let name = &policies.previous().activation_name;
    let worker =
        PathBuf::from(std::env::var_os("TRIX_WORKER").context("Missing TRIX_WORKER wrapper")?);
    ensure!(
        worker.is_absolute(),
        "Expected an absolute TRIX_WORKER path"
    );
    println!("Deployment log: journalctl -fu {name}-activate.service");
    let mut service = Command::new("sudo");
    service
        .arg("systemd-run")
        .arg(format!("--unit={name}-activate"))
        .args([
            "--collect",
            "--wait",
            "--service-type=exec",
            "--working-directory=/",
        ])
        .arg(worker)
        .arg("activate")
        .arg(&old.active)
        .arg(&old.boot)
        .arg(old.number.to_string())
        .arg(&new.base)
        .arg(&new.target);
    if let Some(mode) = &old.specialisation {
        service.arg("--specialisation").arg(mode);
    }
    if let Some(number) = new.generation {
        service.arg("--generation").arg(number.to_string());
    }
    if stateful {
        service.arg("--stateful");
    }
    run(&mut service)
}

#[derive(Debug, clap::Args)]
pub(crate) struct Worker {
    active: PathBuf,
    boot: PathBuf,
    number: u64,
    base: PathBuf,
    target: PathBuf,
    #[arg(long)]
    specialisation: Option<String>,
    #[arg(long)]
    generation: Option<u64>,
    #[arg(long)]
    stateful: bool,
}

impl Worker {
    pub(crate) fn execute(self, paths: &Paths) -> Result<()> {
        let old = Snapshot {
            active: self.active,
            boot: self.boot,
            number: self.number,
            specialisation: self.specialisation,
        };
        let new = Candidate {
            base: self.base,
            target: self.target,
            generation: self.generation,
        };
        let policies = Policies::load(&old.active, &new.target)?;
        let previous = policies.previous();
        let name = &previous.activation_name;
        // File::try_lock uses flock on Linux, also held by mode switches.
        let lock = File::options().create(true).append(true).open(
            paths
                .current
                .with_file_name(format!("{name}-activation.lock")),
        )?;
        lock.try_lock()
            .context("Another activation holds the lock")?;
        old.unchanged(paths)?;
        let mode = old.specialisation.as_deref();
        ensure!(
            selected(&new.base, mode)? == new.target,
            "Selected system differs from the reviewed target"
        );
        check_generation(paths, &new.base, new.generation)?;
        let migrations = policies.migrations(&old.active, &new.target, false)?;
        ensure!(
            migrations.is_empty() || self.stateful,
            "Stateful upgrade requires --stateful: {}",
            migrations.join(", ")
        );
        if previous.guards != policies.target.guards {
            previous.check(Phase::Guard, mode, true)?;
        }
        policies.target.check(Phase::Guard, mode, true)?;
        old.unchanged(paths)?;
        if let Err(failure) = trial(paths, &old, &new.target, &policies.target) {
            eprintln!("Trial failed: {failure:#}");
            ensure!(
                migrations.is_empty() && !policies.manual(),
                "No automatic downgrade. Inspect data and services before recovery."
            );
            trial_snapshot(paths, &old, &new.target)?;
            eprintln!("Reactivating {}", old.active.display());
            trial(paths, &old, &old.active, previous)
                .context("Failed to restore and verify the previous configuration")?;
            bail!("Trial failed. Previous configuration restored and verified.");
        }
        install(paths, &old, &new, policies.target.install_bootloader)
    }
}

fn trial_snapshot(paths: &Paths, old: &Snapshot, target: &Path) -> Result<Snapshot> {
    let current = Snapshot::capture(paths)?;
    ensure!(
        current.boot == old.boot
            && current.number == old.number
            && (current.active == old.active || current.active == target),
        "Another activation took over. Not changing the active system or boot profile."
    );
    Ok(current)
}

fn trial(paths: &Paths, old: &Snapshot, target: &Path, policy: &Policy) -> Result<()> {
    run(Command::new("timeout")
        .args(["-k", "30s", "15m"])
        .arg(target.join("bin/switch-to-configuration"))
        .arg("test"))?;
    let start = Instant::now();
    let grace = Duration::from_secs(policy.startup_grace_seconds);
    loop {
        let health = policy.check(Phase::Verify, old.specialisation.as_deref(), true);
        let current = trial_snapshot(paths, old, target)?;
        if health.is_ok() && current.active == target {
            return Ok(());
        }
        let remaining = grace.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            health.context("Generation did not become healthy")?;
            bail!("Trial did not activate {}", target.display());
        }
        thread::sleep(remaining.min(Duration::from_secs(5)));
    }
}

fn check_generation(paths: &Paths, base: &Path, number: Option<u64>) -> Result<()> {
    if let Some(number) = number {
        ensure!(
            generation(paths, number)? == base,
            "Generation {number} changed since review"
        );
    }
    Ok(())
}

fn set_profile(paths: &Paths, base: &Path, number: Option<u64>) -> Result<()> {
    let mut command = Command::new("nix-env");
    command.arg("--profile").arg(&paths.profile);
    if let Some(number) = number {
        check_generation(paths, base, Some(number))?;
        command.arg("--switch-generation").arg(number.to_string());
    } else {
        command.arg("--set").arg(base);
    }
    run(&mut command)
}

fn install(paths: &Paths, old: &Snapshot, new: &Candidate, install_bootloader: bool) -> Result<()> {
    // Only the parent is installed, even when the trial ran a specialisation.
    set_profile(paths, &new.base, new.generation)?;
    let installed = Snapshot::capture(paths)?;
    ensure!(
        installed.active == new.target
            && installed.boot == new.base
            && new
                .generation
                .is_none_or(|number| installed.number == number),
        "System changed before boot installation"
    );
    let mut boot = Command::new("timeout");
    boot.args(["-k", "30s", "10m"])
        .arg(new.base.join("bin/switch-to-configuration"))
        .arg("boot");
    if install_bootloader {
        boot.env("NIXOS_INSTALL_BOOTLOADER", "1");
    }
    if let Err(failure) = run(&mut boot) {
        eprintln!(
            "Boot installation failed: {failure:#}. Inspect the boot partition before rebooting."
        );
        installed
            .unchanged(paths)
            .context("Not overwriting a competing activation")?;
        set_profile(paths, &old.boot, Some(old.number))
            .context("Failed to restore the previous boot profile")?;
        let restored = Snapshot::capture(paths)?;
        ensure!(
            restored.boot == old.boot && restored.number == old.number,
            "Previous boot profile was not restored"
        );
        bail!("Previous boot profile restored. The verified trial remains active.");
    }
    installed.unchanged(paths)
}

fn dry_activate(target: &Path) -> Result<()> {
    run(Command::new("sudo")
        .arg(target.join("bin/switch-to-configuration"))
        .arg("dry-activate"))
}
