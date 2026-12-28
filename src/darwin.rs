use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

use anyhow::{Context, Result, ensure};

use crate::{Candidate, Paths, Policy, Snapshot, output, run};

const REBUILD: &str = "sw/bin/darwin-rebuild";

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}

pub(crate) fn preflight(
    paths: &Paths,
    old: &Snapshot,
    new: &Candidate,
    policy: &Policy,
) -> Result<()> {
    ensure!(
        fs::read(new.target.join("system"))? == fs::read(old.active.join("system"))?,
        "Candidate architecture differs from the running system."
    );
    for name in ["activate", REBUILD] {
        let tool = new.target.join(name);
        ensure!(executable(&tool), "Missing executable: {}", tool.display());
    }

    // Inspect ownership without executing candidate code before confirmation.
    let tree = new.target.join("etc");
    let managed = paths.etc.join("static");
    let mut directories = vec![PathBuf::new()];
    let mut conflicts = Vec::new();
    while let Some(directory) = directories.pop() {
        for entry in tree.join(&directory).read_dir()? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let relative = directory.join(entry.file_name());
            if kind.is_dir() {
                directories.push(relative);
            } else if kind.is_symlink() {
                let destination = paths.etc.join(&relative);
                if destination.is_symlink() && destination.read_link()? == managed.join(&relative) {
                    continue;
                }
                if !destination.try_exists()? {
                    continue;
                }
                if let Some(hashes) = policy.known_hashes.get(&relative)
                    && !hashes.is_empty()
                    && destination.is_file()
                {
                    let file = fs::File::open(&destination)
                        .with_context(|| format!("Cannot read {}", destination.display()))?;
                    let sum = output(Command::new("shasum").args(["-a", "256"]).stdin(file))?;
                    let digest = sum
                        .split_ascii_whitespace()
                        .next()
                        .context("Empty shasum output")?;
                    if hashes.iter().any(|hash| hash == digest) {
                        continue;
                    }
                }
                conflicts.push(format!(
                    "Unmanaged file: {}. Review and move it aside before switching.",
                    destination.display()
                ));
            }
        }
    }
    ensure!(conflicts.is_empty(), "{}", conflicts.join("\n"));
    Ok(())
}

fn points_to(link: &Path, expected: &Path) -> Result<()> {
    let actual = link
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", link.display()))?;
    ensure!(
        actual == expected,
        "{} points to {}, expected {}",
        link.display(),
        actual.display(),
        expected.display()
    );
    Ok(())
}

pub(crate) fn verify(paths: &Paths, system: &Path) -> Result<()> {
    points_to(
        &paths.etc.join("static"),
        &system.join("etc").canonicalize()?,
    )
}

pub(crate) fn activate(
    paths: &Paths,
    old: &Snapshot,
    new: &Candidate,
    interactive: bool,
) -> Result<()> {
    old.unchanged(paths)?;
    let path = env::var_os("PATH").context("PATH not set")?;
    let nix_env = env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("nix-env"))
        .find(|tool| executable(tool))
        .context("nix-env not found.")?;
    let mut select = crate::sudo(interactive);
    select
        .arg("-H")
        .arg(nix_env)
        .arg("--profile")
        .arg(&paths.profile);
    match new.generation {
        Some(number) => select.arg("--switch-generation").arg(number.to_string()),
        None => select.arg("--set").arg(&new.base),
    };
    run(&mut select)?;
    points_to(&paths.profile, &new.base).context("System profile changed before activation.")?;
    run(crate::sudo(interactive)
        .arg("-H")
        .arg(new.target.join(REBUILD))
        .arg("activate"))?;
    points_to(&paths.profile, &new.base)?;
    points_to(&paths.current, &new.target)
}

pub(crate) fn notify(state: &Path, message: &str) -> Result<()> {
    let stamp = state.join("notification");
    if stamp.try_exists()? && fs::read_to_string(&stamp)? == message {
        return Ok(());
    }
    let script = "on run argv\ndisplay notification (item 1 of argv) with title \"trix\"\nend run";
    run(Command::new("osascript").arg("-e").arg(script).arg(message))?;
    fs::write(stamp, message)?;
    Ok(())
}
