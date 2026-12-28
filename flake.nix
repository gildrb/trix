{
  description = "Review, prebuild and switch nix-darwin generations from Git";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";

  outputs =
    { self, nixpkgs }:
    let
      darwin = [
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      each =
        systems: build: nixpkgs.lib.genAttrs systems (system: build nixpkgs.legacyPackages.${system});
    in
    {
      darwinModules.default = import ./module.nix;
      packages = each darwin (pkgs: {
        default = pkgs.callPackage ./package.nix { };
      });
      apps = each darwin (pkgs: {
        default = {
          type = "app";
          program = pkgs.lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          meta.description = self.packages.${pkgs.stdenv.hostPlatform.system}.default.meta.description;
        };
      });
      checks =
        each
          (
            darwin
            ++ [
              "x86_64-linux"
              "aarch64-linux"
            ]
          )
          (
            pkgs:
            {
              deployment =
                pkgs.runCommand "check-deployment"
                  {
                    nativeBuildInputs = [
                      pkgs.python3
                      pkgs.git
                      pkgs.writableTmpDirAsHomeHook
                    ];
                  }
                  ''
                    cp ${./deploy.py} deploy.py
                    cp ${./test_deploy.py} test_deploy.py
                    python3 -m unittest -v
                    touch "$out"
                  '';
            }
            // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isDarwin {
              package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
            }
          );
    };
}
