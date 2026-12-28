import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

BINARY = sys.argv.pop(1)

# Record the actual argv. Simulate only the filesystem effects of the two
# privileged commands; never dispatch a command supplied to sudo.
BOUNDARY = """
import json
import os
import sys
from pathlib import Path

home = Path.home()
profile = home / 'nix/var/nix/profiles/system'
command = Path(sys.argv[0]).name
args = sys.argv[1:]
with (home / 'calls').open('a') as log:
    print(json.dumps([command, *args]), file=log)
if command == os.getenv('FAIL'):
    sys.exit('injected failure')

if command == 'nix' and args[0] == 'build':
    link = Path(args[args.index('--out-link') + 1])
    link.unlink(missing_ok=True)
    link.symlink_to(home / 'candidate')
    print(home / 'candidate')
elif command == 'sudo':
    if Path(args[1]).name == 'nix-env':
        if args[-2] == '--set':
            generation = profile.with_name('system-13-link')
            generation.symlink_to(args[-1])
        else:
            generation = profile.with_name(f'system-{args[-1]}-link')
        profile.unlink()
        profile.symlink_to(generation)
    elif args[-1] == 'activate':
        (home / 'run/current-system').unlink()
        (home / 'run/current-system').symlink_to(Path(args[1]).parents[2])
    else:
        sys.exit('unexpected sudo command')
elif command != 'osascript' and [command, *args[:2]] != ['nix', 'store', 'diff-closures']:
    sys.exit('unexpected command')
"""


class DeployTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name).resolve()
        self.bin = self.home / "bin"
        self.bin.mkdir()
        self.env = {
            "HOME": str(self.home),
            "TMPDIR": str(self.home),
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "GIT_CONFIG_NOSYSTEM": "1",
            "PYTHONDONTWRITEBYTECODE": "1",
            "TRIX_TEST_ROOT": str(self.home),
            "TRIX_TEST_OS": "darwin",
        }
        boundary = self.bin / "boundary"
        boundary.write_text(f"#!{sys.executable}\n" + BOUNDARY)
        boundary.chmod(0o755)
        for name in ["nix", "nix-env", "sudo", "osascript"]:
            (self.bin / name).symlink_to(boundary)

        origin = self.home / "origin"
        self.repo = self.home / "checkout"
        self.git("init", "-b", "main", origin)

        def commit(description):
            (origin / "flake.nix").write_text(description)
            self.git("-C", origin, "add", "flake.nix")
            self.git(
                "-C",
                origin,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-m",
                description,
            )
            return self.git("-C", origin, "rev-parse", "HEAD")

        self.base = commit("base")
        self.git("clone", origin, self.repo)
        (self.repo / "flake.nix").write_text("local edits")
        self.upstream = commit("upstream")

        self.old = self.home / "old"
        self.candidate = self.home / "candidate"
        for system, revision in [
            (self.old, self.base),
            (self.candidate, self.upstream),
        ]:
            (system / "etc").mkdir(parents=True)
            (system / "sw/bin").mkdir(parents=True)
            (system / "system").write_text("aarch64-darwin")
            (system / "darwin-version.json").write_text(
                json.dumps({"configurationRevision": revision})
            )
            (system / "activate").symlink_to(boundary)
            (system / "sw/bin/darwin-rebuild").symlink_to(boundary)
        self.profile = self.home / "nix/var/nix/profiles/system"
        self.profile.parent.mkdir(parents=True)
        self.profile.with_name("system-9-link").symlink_to(self.old)
        self.profile.symlink_to("system-9-link")
        self.current = self.home / "run/current-system"
        self.current.parent.mkdir()
        self.current.symlink_to(self.old)
        (self.home / "etc").mkdir()
        (self.home / "etc/static").symlink_to(self.current / "etc")

    def git(self, *args):
        return subprocess.check_output(
            ["git", *args], env=self.env, text=True, stderr=subprocess.STDOUT
        ).strip()

    def cli(self, action, answer="", *, error=None, **env):
        log = self.home / "calls"
        log.write_text("")
        result = subprocess.run(
            [BINARY, "entrypoint", "--exact", "--nocapture"],
            cwd=Path(__file__).parent,
            check=False,
            env=self.env
            | env
            | {
                "TRIX_TEST_ARGS": json.dumps(
                    [action, "--repo", str(self.repo), "--host", "laptop"]
                )
            },
            input=answer,
            text=True,
            capture_output=True,
        )
        self.assertEqual(
            result.returncode, 0 if error is None else 1, result.stdout + result.stderr
        )
        if error is not None:
            self.assertIn(error, result.stderr)
        self.calls = [json.loads(line) for line in log.read_text().splitlines()]
        return result.stdout

    def commands(self, name):
        return [args for command, *args in self.calls if command == name]

    def assert_review(self):
        build, diff = self.commands("nix")
        self.assertEqual(build[0], "build")
        self.assertIn("--no-update-lock-file", build)
        self.assertIn("--print-out-paths", build)
        (flake,) = [urlsplit(arg) for arg in build if arg.startswith("git+file:")]
        self.assertEqual(flake.path, urlsplit(self.repo.as_uri()).path)
        self.assertEqual(parse_qs(flake.query)["rev"], [self.upstream])
        self.assertEqual(flake.fragment, "darwinConfigurations.laptop.system")
        self.assertEqual(
            diff, ["store", "diff-closures", str(self.old), str(self.candidate)]
        )
        self.assertEqual(self.git("-C", self.repo, "rev-parse", "HEAD"), self.base)
        self.assertEqual((self.repo / "flake.nix").read_text(), "local edits")

    def assert_activation(self, system, option, value):
        self.assertEqual(
            self.commands("sudo"),
            [
                [
                    "-H",
                    str(self.bin / "nix-env"),
                    "--profile",
                    str(self.profile),
                    option,
                    str(value),
                ],
                ["-H", str(system / "sw/bin/darwin-rebuild"), "activate"],
            ],
        )
        self.assertEqual(self.current.resolve(), system)

    def test_status_distinguishes_local_edits_from_running_and_upstream(self):
        (self.home / "etc/static").unlink()
        report = self.cli("status")
        for expected in [self.base, self.upstream, "dirty", "etc/static"]:
            self.assertIn(expected, report)
        self.assertEqual(self.calls, [])

    def test_preflight_names_unmanaged_file_and_missing_prerequisite_before_sudo(self):
        conflict = self.home / "etc/config"
        conflict.write_text("keep this")
        (self.candidate / "etc/config").symlink_to(self.candidate / "system")
        missing = str(self.home / "missing")
        (self.candidate / "etc/trix.json").write_text(
            json.dumps({"requiredPaths": [missing]})
        )
        self.cli("switch", "y\n", error=str(conflict))
        self.assertEqual(self.commands("sudo"), [])
        self.assertEqual(conflict.read_text(), "keep this")
        conflict.unlink()
        self.cli("switch", "y\n", error=missing)
        self.assertEqual(self.commands("sudo"), [])

    def test_current_generation_skips_background_work_and_second_activation(self):
        self.cli("switch", "y\n")
        self.cli("prebuild")
        self.assertEqual(self.calls, [])
        self.cli("switch")
        self.assertEqual(self.commands("sudo"), [])

    def test_preview_ignores_dirty_checkout(self):
        self.cli("preview")
        self.assert_review()
        self.assertEqual(self.commands("sudo"), [])

    def test_declined_switch_stops_after_review(self):
        self.cli("switch", "n\n", error="Cancelled")
        self.assert_review()
        self.assertEqual(self.commands("sudo"), [])

    def test_switch_activates_reviewed_revision(self):
        self.cli("switch", "y\n")
        self.assert_review()
        self.assert_activation(self.candidate, "--set", self.candidate)

    def test_switch_rejects_mismatched_build_before_sudo(self):
        (self.candidate / "darwin-version.json").write_text(
            (self.old / "darwin-version.json").read_text()
        )
        self.cli("switch", "y\n", error=self.upstream)
        self.assertEqual(self.commands("sudo"), [])

    def test_failed_verification_reports_missing_path_after_activation(self):
        missing = str(self.home / "missing")
        (self.candidate / "etc/trix.json").write_text(
            json.dumps({"verifyPaths": [missing]})
        )
        self.cli("switch", "y\n", error=missing)
        self.assert_activation(self.candidate, "--set", self.candidate)
        self.cli("verify", error=missing)
        self.assertEqual(self.commands("sudo"), [])

    def test_rollback_without_checkout_skips_gaps_and_newer_generations(self):
        self.repo.rename(self.home / "offline")
        for number in [2, 12, 15]:
            self.profile.with_name(f"system-{number}-link").symlink_to(self.candidate)
        self.profile.unlink()
        self.profile.symlink_to("system-12-link")
        self.current.unlink()
        self.current.symlink_to(self.candidate)
        report = self.cli("history")
        self.assertLess(report.index(self.upstream), report.index(self.base))
        self.cli("rollback", "y\n")
        self.assertEqual(
            self.commands("nix"),
            [["store", "diff-closures", str(self.candidate), str(self.old)]],
        )
        self.assert_activation(self.old, "--switch-generation", 9)

    def test_prebuild_retries_failures_and_notifies_once_per_outcome(self):
        for failure, message in [
            ("nix", "failed"),
            ("nix", None),
            ("", "ready"),
            ("", None),
        ]:
            self.cli(
                "prebuild", FAIL=failure, error="injected failure" if failure else None
            )
            self.assertEqual(self.commands("sudo"), [])
            notifications = self.commands("osascript")
            self.assertEqual(len(notifications), int(message is not None))
            if message:
                self.assertIn(message, notifications[0][-1])

    def test_failed_notification_is_retried(self):
        self.cli("prebuild", FAIL="osascript", error="injected failure")
        self.assertEqual(self.commands("sudo"), [])
        self.cli("prebuild")
        self.assertEqual(self.commands("sudo"), [])
        self.assertIn("ready", self.commands("osascript")[0][-1])


if __name__ == "__main__":
    unittest.main()
