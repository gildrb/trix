{
  lib,
  rustPlatform,
  stdenv,
  makeWrapper,
  coreutils,
  curl,
  git,
  nix,
  python3,
  systemd,
  command ? "trix",
  settings ? null,
}:
let
  tools = lib.makeBinPath (
    [
      coreutils
      curl
      git
    ]
    ++ lib.optional stdenv.isLinux systemd
  );
  systemPath =
    if stdenv.isDarwin then
      "/nix/var/nix/profiles/default/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    else
      "/run/wrappers/bin:/run/current-system/sw/bin";
  manifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
in
rustPlatform.buildRustPackage {
  pname = manifest.package.name;
  inherit (manifest.package) version;
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./tests
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;
  nativeBuildInputs = [ makeWrapper ];
  nativeCheckInputs = [
    python3
    git
    coreutils
  ];
  postInstall = ''
    wrapProgram "$out/bin/trix" \
      --set TRIX_WORKER "$out/bin/trix" \
      --prefix PATH : '${tools}:${systemPath}:${lib.makeBinPath [ nix ]}' \
      ${if settings == null then "--unset TRIX_CONFIG" else "--set TRIX_CONFIG ${settings}"}
    ${lib.optionalString (command != "trix") ''ln -s trix "$out/bin/"${lib.escapeShellArg command}''}
  '';
  meta = {
    inherit (manifest.package) description;
    mainProgram = command;
    platforms = lib.platforms.darwin ++ lib.platforms.linux;
    license = lib.licenses.mit;
  };
}
