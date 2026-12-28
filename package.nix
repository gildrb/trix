{
  lib,
  stdenvNoCC,
  makeWrapper,
  python3,
  git,
  nix,
  command ? "darwin-deploy",
  settings ? null,
}:
stdenvNoCC.mkDerivation {
  pname = "darwin-deploy";
  version = "0.1.0";
  dontUnpack = true;
  nativeBuildInputs = [ makeWrapper ];
  installPhase = ''
    mkdir -p "$out/bin"
    makeWrapper ${lib.getExe python3} "$out/bin/"${lib.escapeShellArg command} \
      --add-flags '-I -u ${./deploy.py}' \
      --prefix PATH : '${lib.makeBinPath [ git ]}:/nix/var/nix/profiles/default/bin:${lib.makeBinPath [ nix ]}:/usr/bin:/bin:/usr/sbin:/sbin' \
      ${
        if settings == null then
          "--unset DARWIN_DEPLOY_CONFIG"
        else
          "--set DARWIN_DEPLOY_CONFIG ${settings}"
      }
  '';
  meta = {
    description = "Preview and deploy a Git revision of a nix-darwin system";
    mainProgram = command;
    platforms = lib.platforms.darwin;
    license = lib.licenses.mit;
  };
}
