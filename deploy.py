"""Review and activate a fetched nix-darwin generation without pulling a checkout."""

import argparse
import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlencode

CURRENT = Path("/run/current-system")
PROFILE = Path("/nix/var/nix/profiles/system")
ETC = Path("/etc")
STATE = Path.home() / ".local/state/darwin-deploy"


class DeploymentError(Exception):
    pass


ERRORS = (DeploymentError, OSError, ValueError, subprocess.SubprocessError)


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def revision(system):
    metadata = json.loads((system / "darwin-version.json").read_text())
    return metadata.get("configurationRevision")


def policy(system):
    path = system / "deploy.json"
    return json.loads(path.read_text()) if path.exists() else {}


def preflight(system):
    if (system / "system").read_text() != (CURRENT / "system").read_text():
        raise DeploymentError("Candidate architecture differs from the running system.")
    for executable in ["activate", "sw/bin/darwin-rebuild"]:
        if not os.access(system / executable, os.X_OK):
            raise DeploymentError(f"Missing executable: {system / executable}")
    settings = policy(system)
    problems = [
        f"Missing prerequisite: {p}"
        for p in settings.get("requiredPaths", [])
        if not Path(p).exists()
    ]
    # Match nix-darwin's /etc ownership checks, without running any candidate
    # code (even in check mode) as root before the operator confirms.
    known = settings.get("knownHashes", {})
    tree = system / "etc"
    for source in tree.rglob("*"):
        if not source.is_symlink():
            continue
        relative = source.relative_to(tree)
        destination = ETC / relative
        if (
            destination.is_symlink()
            and destination.readlink() == ETC / "static" / relative
        ):
            continue
        if not destination.exists():
            continue
        hashes = known.get(str(relative))
        if hashes and destination.is_file():
            with destination.open("rb") as file:
                if hashlib.file_digest(file, "sha256").hexdigest() in hashes:
                    continue
        problems.append(
            f"Unmanaged file: {destination}. Review and move it aside before switching."
        )
    if problems:
        raise DeploymentError("\n".join(problems))


def drift(system):
    for path, target in [
        (CURRENT, system),
        (PROFILE, system),
        (ETC / "static", system / "etc"),
    ]:
        if path.resolve() != target.resolve():
            yield f"{path} points to {path.resolve()}, expected {target.resolve()}"
    settings = policy(system)
    for path in settings.get("verifyPaths", []):
        if not Path(path).exists():
            yield f"Missing: {path}"
    for path, target in settings.get("verifyLinks", {}).items():
        link = Path(path)
        if (
            not link.is_symlink()
            or not link.exists()
            or link.resolve() != Path(target).resolve()
        ):
            yield f"{path} does not link to {target}"


def verify(system):
    failures = list(drift(system))
    if failures:
        raise DeploymentError("Verification failed:\n" + "\n".join(failures))
    print(f"Verified: {system}")


@dataclass(frozen=True)
class Source:
    repo: Path
    branch: str
    host: str

    def git(self, *args):
        return output("git", "-C", self.repo, *args)

    def fetch(self):
        self.git("check-ref-format", "--branch", self.branch)
        self.git(
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "origin",
            f"+refs/heads/{self.branch}:refs/remotes/origin/{self.branch}",
        )
        return self.git(
            "rev-parse", "--verify", f"refs/remotes/origin/{self.branch}^{{commit}}"
        )

    def build(self, commit):
        query = urlencode({"ref": f"refs/remotes/origin/{self.branch}", "rev": commit})
        flake = (
            f"git+{self.repo.as_uri()}?{query}#darwinConfigurations.{self.host}.system"
        )
        link = STATE / "candidate"
        system = Path(
            output(
                "nix",
                "build",
                "--out-link",
                link,
                "--print-out-paths",
                "--no-update-lock-file",
                flake,
            )
        )
        if link.resolve(strict=True) != system:
            raise DeploymentError("Build output does not match the candidate link.")
        declared = revision(system)
        if declared is not None and declared != commit:
            raise DeploymentError(
                f"Candidate declares {declared}, expected {commit}. Check system.configurationRevision."
            )
        preflight(system)
        return system

    def describe(self, commit, active):
        dirty = self.git("status", "--porcelain")
        print(
            f"Checkout: {self.git('rev-parse', 'HEAD')} ({'dirty, ignored' if dirty else 'clean'})"
        )
        print(f"origin/{self.branch}: {commit}")
        if active == commit:
            print("Running the upstream revision.")
        elif (
            active
            and re.fullmatch("[0-9a-f]{40}", active)
            and subprocess.run(
                ["git", "-C", self.repo, "cat-file", "-e", f"{active}^{{commit}}"],
                stderr=subprocess.DEVNULL,
                check=False,
            ).returncode
            == 0
        ):
            commits = self.git(
                "log",
                "--left-right",
                "--oneline",
                "--max-count=12",
                f"{active}...{commit}",
            )
            print(f"Changes (< running only, > upstream only; latest 12):\n{commits}")
        else:
            print(
                "Running revision unavailable in this checkout; compare the closures with preview."
            )


def generation():
    link = PROFILE.readlink()
    match = re.fullmatch(r"system-(\d+)-link", link.name)
    if not match:
        raise DeploymentError(f"Unrecognized profile link: {link}")
    return int(match[1])


def previous(number):
    generations = []
    for path in PROFILE.parent.glob("system-*-link"):
        match = re.fullmatch(r"system-(\d+)-link", path.name)
        if match and int(match[1]) < number:
            generations.append((int(match[1]), path))
    if not generations:
        raise DeploymentError("No previous system generation retained.")
    older, link = max(generations)
    return older, link.resolve(strict=True)


def review(system, old):
    print(f"Candidate: {system}")
    subprocess.run(["nix", "store", "diff-closures", old, system], check=True)


def activate(system, old, number, rollback=None):
    print(
        "Rollback cannot undo mutable data, application installs or external side effects."
    )
    if input("Activate this exact generation? [y/N] ").strip().lower() != "y":
        raise DeploymentError("Cancelled before activation.")
    if generation() != number or CURRENT.resolve() != old:
        raise DeploymentError("System changed during review. Preview again.")
    nix_env = shutil.which("nix-env")
    if not nix_env:
        raise DeploymentError("nix-env not found.")
    selection = (
        ["--set", system]
        if rollback is None
        else ["--switch-generation", str(rollback)]
    )
    subprocess.run(
        ["sudo", "-H", nix_env, "--profile", PROFILE, *selection], check=True
    )
    try:
        if PROFILE.resolve(strict=True) != system:
            raise DeploymentError("System profile changed before activation.")
        subprocess.run(
            ["sudo", "-H", system / "sw/bin/darwin-rebuild", "activate"], check=True
        )
        verify(system)
    except (*ERRORS, KeyboardInterrupt):
        print(
            f"Switch incomplete. Inspect status. To reselect the previous profile: sudo darwin-rebuild --switch-generation {number}",
            file=sys.stderr,
        )
        raise


def notify(message):
    stamp = STATE / "notification"
    if stamp.exists() and stamp.read_text() == message:
        return
    script = 'on run argv\ndisplay notification (item 1 of argv) with title "darwin-deploy"\nend run'
    subprocess.run(["osascript", "-e", script, message], check=True)
    stamp.write_text(message)


def prebuild(source, active, command):
    os.environ["GIT_TERMINAL_PROMPT"] = "0"
    label = f"origin/{source.branch}"
    try:
        commit = source.fetch()
        if commit == active:
            (STATE / "notification").unlink(missing_ok=True)
            (STATE / "candidate").unlink(missing_ok=True)
            return
        label = commit[:12]
        source.build(commit)
    except ERRORS:
        notify(f"{label} failed. Run {command} preview for details.")
        raise
    notify(f"{label} ready. Review with {command} switch.")


def dispatch(args, command):
    old = CURRENT.resolve(strict=True)
    if args.action == "verify":
        verify(old)
        return
    number = generation()
    active = revision(old)
    print(f"Running: {active or 'unknown'}   Profile generation: {number}")
    if args.action == "rollback":
        older, system = previous(number)
        print(f"Rollback to generation {older}: {revision(system) or 'unknown'}")
        preflight(system)
        review(system, old)
        activate(system, old, number, older)
        return
    source = Source(
        args.repo.resolve(),
        args.branch,
        args.host or output("scutil", "--get", "LocalHostName"),
    )
    if not re.fullmatch("[a-zA-Z0-9_-]+", source.host):
        raise DeploymentError(
            "Expected a simple darwinConfigurations name. Set --host explicitly."
        )
    if args.action == "prebuild":
        prebuild(source, active, command)
        return
    if args.action == "status":
        problems = list(drift(old))
        print("Drift: " + ("\n".join(problems) if problems else "none detected"))
    commit = source.fetch()
    source.describe(commit, active)
    if args.action == "status":
        return
    system = source.build(commit)
    print("Preflight passed.")
    review(system, old)
    if args.action == "switch":
        if system == old and not list(drift(old)):
            print("Already active and verified.")
            return
        activate(system, old, number)


def main():
    config = os.environ.get("DARWIN_DEPLOY_CONFIG")
    settings = json.loads(Path(config).read_text()) if config else {}
    command = settings.get("command", "darwin-deploy")
    parser = argparse.ArgumentParser(
        prog=command,
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog="""Commands:
  status     Compare the live system, local edits and upstream commits.
  preview    Build the remote commit and show changes without sudo.
  switch     Review, confirm, activate and verify the exact build.
  verify     Check profile and declared paths without network access.
  rollback   Review and restore the preceding retained generation.
  prebuild   Build pending changes and notify without activating.""",
    )
    parser.add_argument(
        "action",
        choices=["status", "preview", "switch", "verify", "rollback", "prebuild"],
    )
    parser.add_argument(
        "--repo",
        type=Path,
        default=settings.get("repository", "/etc/nix-darwin"),
        help="local Git checkout (default: %(default)s)",
    )
    parser.add_argument(
        "--branch",
        default=settings.get("branch", "main"),
        help="branch on origin (default: %(default)s)",
    )
    parser.add_argument(
        "--host",
        default=settings.get("host"),
        help="darwinConfigurations key (default: LocalHostName)",
    )
    args = parser.parse_args()
    try:
        STATE.mkdir(parents=True, exist_ok=True, mode=0o700)
        with (STATE / "lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise DeploymentError(
                    "Another deployment is in progress. Retry when it finishes."
                ) from None
            dispatch(args, command)
    except (*ERRORS, EOFError, KeyboardInterrupt) as error:
        print(f"{command}: {str(error) or 'cancelled'}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
