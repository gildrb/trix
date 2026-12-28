# Trix

Trix builds a Git revision, previews the changes and verifies activation on NixOS and nix-darwin. A Rust CLI runs the deployment. Nix modules declare what counts as healthy and when rollback is safe.

## Install

Run a pinned release with Nix:

```sh
nix run github:gildrb/trix/v0.3.0 -- --help
```

Or download an archive and `SHA256SUMS` from [GitHub Releases](https://github.com/gildrb/trix/releases/latest). Choose `darwin` for macOS or `linux` for NixOS, and `aarch64` for Apple Silicon or ARM64, `x86_64` for Intel or AMD64.

Verify the archive before extraction. Example for Apple Silicon:

```sh
grep '  trix-0.3.0-aarch64-darwin.tar.gz$' SHA256SUMS | shasum -a 256 -c -
tar -xzf trix-0.3.0-aarch64-darwin.tar.gz
./trix --version
```

The archive contains `trix` and its license. Put `trix` on `PATH` alongside Git, Nix and sudo. Linux needs systemd. Health checks can require curl and GNU `timeout`. macOS archives are not notarized. The Nix package supplies the helper tools.

## Try a preview

From an existing NixOS or nix-darwin machine with flakes enabled and a local checkout:

```sh
nix run github:gildrb/trix -- preview --repo /path/to/flake --host laptop
```

This fetches `origin/main` without pulling, rebasing or including local edits. `--source checkout` uses committed `HEAD` without fetching. `--host` names the flake output, not a remote deployment target. Defaults: the local hostname and `/etc/nixos` or `/etc/nix-darwin`.

## Install with a flake

Add `inputs.trix.url = "github:gildrb/trix";` and commit the updated `flake.lock`. Pass `trix` and `self` into the host module or use the following module expressions directly inside the flake's `outputs`.

NixOS example:

```nix
{
  imports = [ trix.nixosModules.default ];
  system.configurationRevision = self.rev or null;
  programs.trix = {
    enable = true;
    host = "node";
    units = [ "sshd.service" ];
    http.api = "http://127.0.0.1:8080/health";
    statefulUnits = [ "system/postgresql.service" ];
    startupGraceSeconds = 90;
    rollback = "automatic";
  };
}
```

nix-darwin example:

```nix
{
  imports = [ trix.darwinModules.default ];
  system.configurationRevision = self.rev or null;
  programs.trix = {
    enable = true;
    host = "laptop";
    command = "mac";
    interval = 3600;
    requiredPaths = [ "/etc/nix-darwin/.git" ];
    verifyPaths = [ "/run/current-system/sw/bin/darwin-rebuild" ];
  };
}
```

Activate once with the normal host rebuild command or `nix run github:gildrb/trix -- switch` with the same repository and host flags as the preview. The module installs `trix` and the optional command alias. It does not change sudo policy.

Evaluation is pure by default. If your flake imports a local hardware configuration outside the repository, set `programs.trix.impure = true;` and activate once with your normal rebuild command using `--impure`. The installed Trix then passes `--impure` to `nix build` for `preview`, `prebuild` and `switch`. Only enable this for trusted flakes: evaluation can read local files and environment variables, so the same Git revision can produce different systems. Use `switch --expected PATH` to require the previewed store path.

## Review and apply a generation

| Command | Effect |
| --- | --- |
| `trix status` | Compare the running generation, profile, checkout and selected source. Report drift. |
| `trix preview` | Build and compare closures. Also show changed system and user units on Linux. |
| `trix switch` | Repeat the review, ask for confirmation, then activate the reviewed store path. |
| `trix verify` | Check the active generation without Git or a rebuild. Fail on drift or unhealthy probes. |
| `trix history` | List retained system profiles, generation numbers and available revisions. |
| `trix rollback` | Review and select the preceding retained generation, skipping gaps. |
| `trix prebuild` | Prepare a pending candidate in `~/.local/state/trix` without activation. |

## Use Trix in scripts

**Breaking change in 0.3:** piped `y` no longer authorizes a switch. Use `--yes` after review. A non-interactive rollback also requires `--generation N` from `trix history`. `--yes` does not bypass migration checks, supply a missing generation or grant sudo access.

```sh
trix status --json --fields deployment,outcome
trix preview --json
trix switch --yes --json
```

Pass `--expected PATH` to `switch` to reject a different build. The path is `changes.candidate.path` in the preview JSON. A refused switch returns a continuation with this guard.

`--json` disables prompts without granting consent. Success writes one document to stdout. Failure writes one error document to stderr, with `reason`, `status`, `message` and recovery instructions when available. `trix help --all --json` lists the result fields. `--debug` adds diagnostics on stderr.

| Exit | Meaning |
| --- | --- |
| 0 | Completed query or operation, including unchanged |
| 1 | Operation failed, incomplete or unconfirmed |
| 2 | Invalid input or missing consent |
| 130 | Canceled locally |

`status` reports drift as data. `verify` fails on drift. A failed local wait does not stop a supervised trial. Inspect the service journal before retrying.

Human output: queries on stdout, prompts and receipts on stderr. Piped mutations print only the resulting store path on success. Piped history is tab-separated with a header. `--details` expands changes and host reports. On Linux, only `preview --details` requests a privileged dry run without switching.

Prompts require terminal stdin and stderr. Piping stdout alone preserves interaction. CI, `--non-interactive` and detected agents disable prompts. `--non-interactive=false` overrides agent detection only. `TRIX_ACCESSIBLE=1` selects plain output. `--no-color` or nonempty `NO_COLOR` overrides `FORCE_COLOR`. Set `TRIX_GUIDANCE_DISABLED` to hide optional human suggestions.

## Protect NixOS deployments

After confirmation, Trix runs a dry activation and starts a systemd service. Closing the terminal does not cancel the trial. Follow it with `journalctl -fu trix-activate.service`. `preview --details` explicitly requests a privileged dry activation without starting a trial.

The worker checks the reviewed profile and active mode under a lock, runs workload guards, then tests the candidate in the same specialisation. Only a healthy trial advances the boot profile to the parent generation. On failure, Trix restores and verifies the previous system unless either generation specifies `rollback = "manual"` or protected units changed. A boot installation failure leaves the tested system running and attempts to restore the previous profile; inspect the boot partition before rebooting.

`statefulUnits` covers additions, removals and changes to named units and their drop-ins across both generations. Back up the data before `switch --stateful` or `rollback --stateful`. Nix cannot reverse database migrations.

## Check macOS before activation

Trix checks the platform, activation tools, prerequisites and unmanaged `/etc` conflicts before sudo. After activation it checks the profile, `/run/current-system`, `/etc/static` and declared probes. Rollback is manual: reactivating a generation cannot undo application installs, mutable files or external actions.

Set `interval` in seconds to schedule background builds for the Darwin primary user. Notifications report readiness or failure. Log: `~/Library/Logs/trix.log`. No background switch.

## Declare host checks

Each generation carries its own policy in `etc/trix.json`. `checks` maps names to argument lists starting with an absolute executable. NixOS `guards` use the same format, immediately before the trial. Commands receive `TRIX_PHASE` (`baseline`, `guard` or `verify`) and `TRIX_SPECIALISATION` (empty for the parent). Use read-only probes that finish within 15 seconds. The Linux worker runs them as root; interactive checks run as the caller. Never put credentials in the policy or arguments.

See [module options](module.nix) for `userUnits`, `verifyLinks`, `source`, `repository`, `branch` and other settings.

## Limitations

Local machines only. Requires an existing numbered system profile and a trusted, locked configuration flake. Trix does not bootstrap an OS, deploy uncommitted changes or replace backups. Without the module, generation-specific checks and stateful-unit declarations are unavailable. Without `system.configurationRevision`, revision reporting may be incomplete. Preview builds the flake; activation runs its code with elevated privileges.

## Development

`nix flake check` builds the locked Rust package and exercises both deployment paths against temporary Git repositories and disposable system profiles. Python is used only for the process fixtures. CI runs on Linux and macOS.

For a release, update the version in `Cargo.toml` and `Cargo.lock`, then push a matching `vMAJOR.MINOR.PATCH` tag. The release workflow tests all four native builds, checks the extracted executables and publishes the archives with `SHA256SUMS` only if every build passes.

## License

[MIT](LICENSE)
