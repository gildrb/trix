# darwin-deploy

Preview and switch an existing nix-darwin Mac to a Git branch without pulling, stashing or deploying local edits. Optional background builds leave activation to the operator.

## Install

Try it from any directory. Requires a flake-enabled Nix installation, an existing nix-darwin generation and a local Git checkout with an `origin` remote.

```sh
nix run github:gildrb/darwin-deploy -- preview --repo ~/src/nix --host laptop
```

Defaults: `/etc/nix-darwin`, the Mac’s `LocalHostName` and `origin/main`. `--host` selects the `darwinConfigurations` key. `--branch` selects a branch on `origin`.

For repeatable installs add a flake input, commit `flake.lock`, and import the module in the existing `darwinSystem` modules list:

```nix
inputs.darwin-deploy.url = "github:gildrb/darwin-deploy";
```

```nix
modules = [
  inputs.darwin-deploy.darwinModules.default
  {
    system.configurationRevision = inputs.self.rev or null;
    programs.darwin-deploy = {
      enable = true;
      repository = "/Users/alex/src/nix";
      host = "laptop";
      command = "mac";
      interval = 3600;
    };
  }
];
```

Apply once with the existing deployment command. The module builds against the host’s nixpkgs. Without the module, install `inputs.darwin-deploy.packages.${pkgs.stdenv.hostPlatform.system}.default` for the `darwin-deploy` command. Neither installation changes sudo policy.

## Use

| Command | Effect |
| --- | --- |
| `mac status` | Show running revision, profile, drift, local edits and recent upstream differences. |
| `mac preview` | Fetch, build, check prerequisites and compare closures. No sudo. |
| `mac switch` | Repeat preview, ask once, select the reviewed store path, activate and verify. |
| `mac verify` | Check the running system offline. Exit nonzero on drift. |
| `mac rollback` | Review and reactivate the previous retained generation without fetching or rebuilding. |
| `mac prebuild` | Build pending changes and notify on readiness or failure. Never activate. |

### What gets deployed

Fetch updates the remote-tracking ref, not the checkout. The build uses a `git+file` flake pinned to the fetched commit with lock updates forbidden. Each switch shows its own candidate: a push after preview can change the next switch, but a push during confirmation cannot change the path being activated. A per-user lock serializes invocations.

The module’s `interval` is in seconds; omit it to disable the user LaunchAgent. Scheduling needs `system.primaryUser`, noninteractive Git access and macOS notification permission for Script Editor. See `~/Library/Logs/darwin-deploy.log`. Consecutive identical notifications are suppressed. The latest candidate stays rooted under `~/.local/state/darwin-deploy` until replaced or an up-to-date prebuild clears it.

### Host checks

Preflight checks the platform, activation tools and conflicting `/etc` entries. The module supplies known file hashes and optional checks, stored with each generation:

```nix
programs.darwin-deploy = {
  requiredPaths = [ "/Users/alex/src/dotfiles/.git" ];
  verifyPaths = [ "/etc/ssh/ssh_config" ];
  verifyLinks."/Users/alex/.config/editor" = "/Users/alex/src/dotfiles/editor";
};
```

Verification compares the active store path, system profile, `/etc/static` and declared paths and links. Keep checks local: probing an automount can contact a remote server. Missing revision metadata limits Git comparisons; set `system.configurationRevision` as above.

## Limitations and recovery

- For modern nix-darwin on Apple silicon and Intel with the default system profile, a root-level flake and a simple host key. Not a first-install tool. Only enable background builds for trusted repositories.
- Preview does not execute the candidate’s activation script. Permissions, Home Manager collisions and custom activation steps can still fail. The tool does not make third-party activation scripts offline or atomic.
- As with `darwin-rebuild switch`, profile selection precedes activation. On failure inspect `mac status`, then `mac rollback` or use the printed generation number with `sudo darwin-rebuild --switch-generation N`. An older generation may not include this command. Rollback reruns its activation scripts; it cannot reverse data changes, application installs or external effects.

## Development

`nix flake check` runs offline deployment tests with disposable Git repositories and isolated system commands. On macOS it also builds the package. No test switches the host.

## Credits

Built on [Nix](https://github.com/NixOS/nix) and [nix-darwin](https://github.com/nix-darwin/nix-darwin).

## License

[MIT](LICENSE)
