"""Exercise the Linux CLI and its supervised worker against disposable systems."""

import fcntl
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

# Only the external commands are doubles. The service re-enters the Rust CLI
# with the worker arguments supplied by the reviewing process.
BOUNDARY = r"""
import json
import os
import sys
from pathlib import Path

root = Path(os.environ['TRIX_TEST_ROOT'])
current = root / 'run/current-system'
profile = root / 'nix/var/nix/profiles/system'


def record(*event):
    with (root / 'events').open('a') as log:
        log.write(json.dumps(event) + '\n')


def replace(link, target):
    link.unlink()
    link.symlink_to(target)


program, *args = sys.argv
if Path(program).name == 'sudo':
    record('sudo', *args)
    while args[0].startswith('-'):
        args.pop(0)
    program = args.pop(0)
if Path(program).name == 'timeout':
    if args[0] == '-k':
        del args[:2]
    duration, program, *args = args
command = Path(program).name
if command == 'nix' and args[0] == 'build':
    link = Path(args[args.index('--out-link') + 1])
    link.unlink(missing_ok=True)
    link.symlink_to(root / 'new')
    print(root / 'new')
elif command == 'preview-hook':
    record('preview', *args)
    if args[-1] == 'true':
        for index in range(143):
            print(f'private-file-{index}')
elif command == 'nix' and args[:2] == ['store', 'diff-closures']:
    record('diff', *args[2:])
elif command == 'systemd-run':
    record('service', *args)
    worker = args.index(os.environ['TRIX_WORKER'])
    print('service chatter', flush=True)
    print('service diagnostic', file=sys.stderr)
    os.environ['IN_SERVICE'] = 'yes'
    binary = os.environ['TEST_BINARY']
    os.execv(binary, [binary, *args[worker + 1:]])
elif command == 'switch-to-configuration':
    system = Path(program).parents[1]
    name = str(system.relative_to(root))
    action, = args
    if action == 'dry-activate':
        record('dry', name)
    elif action == 'test':
        record('effect', name + ' test', profile.resolve().name)
        replace(current, system)
        if os.getenv('TAKEOVER') == 'active':
            replace(current, root / 'other')
        if os.getenv('TAKEOVER') == 'profile':
            replace(profile, 'system-6-link')
        if name == os.getenv('FAIL_TEST'):
            print('trial chatter')
            print('trial diagnostic', file=sys.stderr)
            sys.exit(6)
    elif action == 'boot':
        record('effect', name + ' boot', profile.resolve().name)
        record('bootloader', os.getenv('NIXOS_INSTALL_BOOTLOADER'))
        if os.getenv('TAKEOVER') == 'boot':
            replace(profile, 'system-6-link')
        if os.getenv('FAIL_BOOT'):
            sys.exit(7)
    else:
        raise ValueError(args)
elif command == 'nix-env':
    assert args[:2] == ['--profile', str(profile)], args
    option, value = args[2:]
    if option == '--set':
        generation = profile.with_name('system-8-link')
        generation.symlink_to(value)
        record('effect', 'set', str(Path(value).relative_to(root)))
    else:
        assert option == '--switch-generation', args
        generation = profile.with_name(f'system-{value}-link')
        record('effect', 'select', value)
    replace(profile, generation.name)
elif command == 'probe':
    label, = args
    phase = os.environ['TRIX_PHASE']
    record('probe', label, phase, os.environ['TRIX_SPECIALISATION'],
           str(current.resolve().relative_to(root)), os.getenv('IN_SERVICE'))
    if label == os.getenv('FAIL_PROBE'):
        sys.exit(3)
elif command == 'systemctl':
    assert 'is-active' in args, args
    record('unit', *args)
    if args[-1] == os.getenv('INACTIVE'):
        sys.exit(3)
elif command == 'curl':
    url = args[args.index('--url') + 1]
    record('http', url)
    if url == os.getenv('UNAVAILABLE'):
        sys.exit(22)
else:
    raise ValueError((program, args))
"""


class LinuxTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(directory.cleanup)
        cls.repo = Path(directory.name).resolve()

        def git(*args):
            return subprocess.check_output(
                ["git", *args],
                cwd=cls.repo,
                text=True,
                env={
                    "HOME": directory.name,
                    "PATH": os.environ["PATH"],
                    "GIT_CONFIG_NOSYSTEM": "1",
                },
            ).strip()

        git("init", "-q", "-b", "main")
        (cls.repo / "flake.nix").write_text("{}")
        git("add", "flake.nix")
        git(
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            "candidate",
        )
        cls.revision = git("rev-parse", "HEAD")

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.current = self.root / "run/current-system"
        self.profile = self.root / "nix/var/nix/profiles/system"
        self.bin = self.root / "bin"
        for path in (
            self.current.parent,
            self.profile.parent,
            self.root / "etc",
            self.bin,
        ):
            path.mkdir(parents=True)

        self.boundary = self.bin / "boundary"
        self.boundary.write_text(f"#!{sys.executable} -S\n" + BOUNDARY)
        self.boundary.chmod(0o755)
        for name in (
            "nix",
            "preview-hook",
            "sudo",
            "systemd-run",
            "timeout",
            "nix-env",
            "curl",
            "systemctl",
            "probe",
            "trix",
        ):
            os.link(self.boundary, self.bin / name)
        self.env = {
            "HOME": str(self.root),
            "TMPDIR": str(self.root),
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "GIT_CONFIG_NOSYSTEM": "1",
            "TRIX_TEST_ROOT": str(self.root),
            "TRIX_TEST_OS": "linux",
            "TRIX_CONFIG": str(self.root / "config.json"),
            "TRIX_WORKER": str(self.bin / "trix"),
            "TEST_BINARY": sys.argv[1],
        }
        self.defaults = {"startupGraceSeconds": 0, "activationName": "fixture"}
        settings = {
            "repository": str(self.repo),
            "command": "trix",
            "branch": "main",
            "source": "checkout",
            "host": "node",
            "previewCommand": str(self.bin / "preview-hook"),
            "policy": {**self.defaults, "checks": self.probe("wrapper")},
        }
        Path(self.env["TRIX_CONFIG"]).write_text(json.dumps(settings))
        self.system("old")
        self.system("new")
        self.current.symlink_to(self.root / "old")
        self.profile.with_name("system-7-link").symlink_to(self.root / "old")
        self.profile.symlink_to("system-7-link")

    def probe(self, label):
        return {label: [str(self.bin / "probe"), label]}

    def system(self, name, **policy):
        system = self.root / name
        for folder in ("bin", "etc/systemd/user", "etc/systemd/system"):
            (system / folder).mkdir(parents=True, exist_ok=True)
        switch = system / "bin/switch-to-configuration"
        if not switch.exists():
            os.link(self.boundary, switch)
        revision = self.revision if name.startswith("new") else "0" * 40
        manifest = dict(self.defaults, revision=revision, **policy)
        (system / "etc/trix.json").write_text(json.dumps(manifest))
        return system

    def cli(self, *args, code=0, answer="", **env):
        log = self.root / "events"
        log.write_text("")
        result = subprocess.run(
            [sys.argv[1], *args],
            check=False,
            env=self.env | env,
            cwd=self.root,
            input=answer,
            text=True,
            capture_output=True,
            timeout=15,
        )
        self.events = [json.loads(line) for line in log.read_text().splitlines()]
        report = result.stdout + result.stderr
        self.assertNotIn("Traceback", report)
        self.assertEqual(result.returncode, code, report)
        if code:
            self.assertEqual(result.stdout, "")
        if "--json" in args:
            if not code:
                self.assertEqual(result.stderr, "")
            self.assertEqual(len(report.splitlines()), 1, report)
            return json.loads(report)
        if not code and args[0] in ("switch", "rollback"):
            self.assertEqual(result.stdout, f"{self.current.resolve()}\n")
        return result.stderr if code else result.stdout

    def calls(self, kind):
        return [args for event, *args in self.events if event == kind]

    def assert_state(self, active, boot, *effects):
        self.assertEqual(self.calls("effect"), list(effects))
        self.assertEqual(self.current.resolve(), self.root / active)
        self.assertEqual(self.profile.resolve(), self.root / boot)

    def test_trial_in_service_before_installing_profile(self):
        self.system("old", checks=self.probe("previous"))
        self.system(
            "new",
            guards=self.probe("idle"),
            checks=self.probe("ready"),
            userUnits={"operator": ["queue.service"]},
        )
        result = self.cli("switch", "--yes", "--json")
        self.assertEqual(result["outcome"], "switched")
        self.assertEqual(result["deployment"]["revision"], self.revision)
        for sudo in self.calls("sudo"):
            self.assertEqual(sudo[0], "-n")
        self.assertEqual(self.calls("dry"), [["new"]])
        (service,) = self.calls("service")
        self.assertTrue(
            any(Path(arg).name == "systemd-run" for arg in self.calls("sudo")[-1])
        )
        for flag in (
            "--unit=fixture-activate.service",
            "--wait",
            "--collect",
            "--service-type=exec",
        ):
            self.assertIn(flag, service)
        self.assertNotIn("--scope", service)
        self.assertEqual(
            self.calls("probe")[0], ["previous", "baseline", "", "old", None]
        )
        self.assertIn(["idle", "guard", "", "old", "yes"], self.calls("probe"))
        self.assertIn(["ready", "verify", "", "new", "yes"], self.calls("probe"))
        self.assertTrue(
            any(
                "operator@.host" in call and "--user" in call
                for call in self.calls("unit")
            )
        )
        self.assert_state(
            "new", "new", ["new test", "old"], ["set", "new"], ["new boot", "new"]
        )
        self.assertEqual(self.calls("bootloader"), [[None]])

    def test_specialisation_runs_but_parent_boots(self):
        previous = self.system("old/specialisation/studio", checks=self.probe("before"))
        self.current.unlink()
        self.current.symlink_to(previous)
        (self.root / "etc/specialisation").write_text("studio\n")
        self.system("new", installBootloader=True)
        target = "new/specialisation/studio"
        self.system(target, checks=self.probe("after"), installBootloader=True)
        self.cli("switch", "--yes")
        self.assertEqual(self.calls("dry"), [[target]])
        self.assertIn(
            ["before", "baseline", "studio", "old/specialisation/studio", None],
            self.calls("probe"),
        )
        self.assertIn(["after", "verify", "studio", target, "yes"], self.calls("probe"))
        self.assert_state(
            target,
            "new",
            [target + " test", "old"],
            ["set", "new"],
            ["new boot", "new"],
        )
        self.assertEqual(self.calls("bootloader"), [["1"]])

    def test_failed_trial_restores_and_verifies_previous_policy(self):
        self.system("old", checks=self.probe("previous"))
        self.system("new", checks=self.probe("replacement"))
        error = self.cli("switch", "--yes", "--json", code=1, FAIL_TEST="new")
        self.assertTrue(error["reason"])
        self.assertTrue(error["message"])
        self.assert_state("old", "old", ["new test", "old"], ["old test", "old"])
        self.assertEqual(
            self.calls("probe")[-1], ["previous", "verify", "", "old", "yes"]
        )

    def test_omitted_checks_stay_omitted_but_declared_http_remains_mandatory(self):
        url = "http://127.0.0.1:8000/health"
        self.system("old", http={"archive": url})
        self.cli("verify", FAIL_PROBE="wrapper")
        self.assertEqual(self.calls("probe"), [])
        self.assertEqual(self.calls("unit"), [])
        self.assertEqual(self.calls("http"), [[url]])
        report = self.cli("switch", "--yes", code=1, UNAVAILABLE=url)
        self.assertIn("archive", report)
        self.assertEqual(self.calls("service"), [])
        self.assert_state("old", "old")

    def test_first_install_uses_trusted_baseline(self):
        (self.root / "old/etc/trix.json").unlink()
        self.system("new", checks=self.probe("candidate"))
        self.cli("switch", "--yes")
        self.assertEqual(
            self.calls("probe")[0], ["wrapper", "baseline", "", "old", None]
        )
        self.assertIn(["candidate", "verify", "", "new", "yes"], self.calls("probe"))
        self.assert_state(
            "new", "new", ["new test", "old"], ["set", "new"], ["new boot", "new"]
        )

    def test_new_unhealthy_probes_do_not_block_previous_generation_recovery(self):
        url = "http://127.0.0.1:8001/health"
        self.system("new", http={"api": url}, units=["worker.service"])
        for failure in ({"UNAVAILABLE": url}, {"INACTIVE": "worker.service"}):
            with self.subTest(failure=failure):
                self.cli("switch", "--yes", code=1, **failure)
                self.assert_state(
                    "old", "old", ["new test", "old"], ["old test", "old"]
                )
                self.assertEqual(self.calls("http"), [[url]])
                self.assertEqual(
                    [call[-1] for call in self.calls("unit")], ["worker.service"]
                )
                self.assertEqual(self.calls("probe"), [])

    def test_preview_requires_details_for_privileged_dry_activation(self):
        self.cli("preview")
        self.assertEqual(self.calls("sudo"), [])
        self.cli("preview", "--details")
        self.assertEqual(self.calls("dry"), [["new"]])
        self.assertEqual(self.calls("service"), [])
        self.assert_state("old", "old")

    def test_switch_only_requests_host_file_list_with_details(self):
        for flags, details in [([], "false"), (["--details"], "true")]:
            review = self.cli("switch", *flags, answer="y\n", code=2)
            self.assertEqual(
                self.calls("preview"), [[str(self.repo), self.revision, details]]
            )
            self.assertEqual("private-file-0" in review, bool(flags))
            self.assertEqual(self.calls("sudo"), [])
            self.assert_state("old", "old")

    def test_busy_guard_runs_in_service_only_after_approval(self):
        self.system("new", guards=self.probe("busy"))
        refusal = self.cli("switch", "--json", answer="y\n", code=2)
        self.assertEqual(refusal["reason"], "confirmation_required")
        self.assertEqual(self.calls("sudo"), [])
        self.assertEqual(self.calls("dry"), [])
        self.assertEqual(self.calls("service"), [])
        self.assertEqual(self.calls("probe"), [])
        self.cli("switch", "--yes", code=1, FAIL_PROBE="busy")
        self.assertEqual(self.calls("probe"), [["busy", "guard", "", "old", "yes"]])
        self.assert_state("old", "old")

    def test_failed_boot_restores_profile_without_reverting_verified_trial(self):
        self.cli("switch", "--yes", code=1, FAIL_BOOT="yes")
        self.assert_state(
            "new",
            "old",
            ["new test", "old"],
            ["set", "new"],
            ["new boot", "new"],
            ["select", "7"],
        )
        self.assertEqual(self.profile.readlink().name, "system-7-link")

    def test_supervised_migration_never_downgrades(self):
        unit = "user/database.service"
        system = self.system("new", statefulUnits=[unit])
        (system / "etc/systemd" / unit).touch()
        refusal = self.cli("switch", "--yes", "--json", code=2)
        self.assertEqual(refusal["reason"], "stateful_required")
        self.assertIn("--stateful", json.dumps(refusal))
        self.assertEqual(self.calls("service"), [])
        self.assert_state("old", "old")
        self.cli("switch", "--yes", "--stateful", code=1, FAIL_TEST="new")
        self.assert_state("new", "old", ["new test", "old"])

    def test_removing_previous_stateful_unit_requires_review_and_worker_consent(self):
        unit = "system/database.service"
        previous = self.system("old", statefulUnits=[unit])
        (previous / "etc/systemd" / unit).touch()
        report = self.cli("switch", "--yes", code=2)
        self.assertIn("database.service", report)
        self.assertEqual(self.calls("service"), [])
        self.assert_state("old", "old")
        candidate = str(self.root / "new")
        report = self.cli(
            "activate",
            str(previous),
            str(previous),
            "7",
            candidate,
            candidate,
            code=1,
        )
        self.assertIn("stateful", report.lower())
        self.assert_state("old", "old")
        self.cli("switch", "--yes", "--stateful", code=1, FAIL_TEST="new")
        self.assert_state("new", "old", ["new test", "old"])

    def test_manual_policy_on_either_generation_blocks_automatic_recovery(self):
        for manual in ("old", "new"):
            with self.subTest(manual=manual):
                self.system(
                    "old", rollback="manual" if manual == "old" else "automatic"
                )
                self.system(
                    "new", rollback="manual" if manual == "new" else "automatic"
                )
                self.current.unlink()
                self.current.symlink_to(self.root / "old")
                self.cli("switch", "--yes", code=1, FAIL_TEST="new")
                self.assert_state("new", "old", ["new test", "old"])

    def test_explicit_rollback_reviews_and_trials_retained_generation(self):
        self.system("old", rollback="manual")
        self.profile.with_name("system-3-link").symlink_to(self.root / "new")
        self.cli("rollback", "--yes", "--generation", "3")
        self.assertEqual(self.calls("dry"), [["new"]])
        self.assertEqual(
            self.calls("diff"), [[str(self.root / "old"), str(self.root / "new")]]
        )
        self.assert_state(
            "new", "new", ["new test", "old"], ["select", "3"], ["new boot", "new"]
        )
        self.assertEqual(self.profile.readlink().name, "system-3-link")

    def test_locked_worker_cannot_start_a_second_trial(self):
        with (self.root / "run/fixture-activation.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.cli("switch", "--yes", code=1)
            self.assertTrue(self.calls("service"))
            self.assert_state("old", "old")

    def test_failed_trial_does_not_replace_competing_activation(self):
        self.system("other")
        self.cli("switch", "--yes", code=1, TAKEOVER="active", FAIL_TEST="new")
        self.assert_state("other", "old", ["new test", "old"])

    def test_changed_profile_prevents_boot_commit(self):
        self.profile.with_name("system-6-link").symlink_to(self.system("other"))
        self.cli("switch", "--yes", code=1, TAKEOVER="profile")
        self.assert_state("new", "other", ["new test", "old"])

    def test_boot_failure_does_not_overwrite_competing_profile(self):
        self.profile.with_name("system-6-link").symlink_to(self.system("other"))
        self.cli("switch", "--yes", code=1, TAKEOVER="boot", FAIL_BOOT="yes")
        self.assert_state(
            "new", "other", ["new test", "old"], ["set", "new"], ["new boot", "new"]
        )


if __name__ == "__main__":
    unittest.main(argv=[sys.argv[0]])
