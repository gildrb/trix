{
  description = "Review, trial and verify NixOS and nix-darwin deployments";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
  inputs.nixpkgsDarwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";

  outputs =
    {
      self,
      nixpkgs,
      nixpkgsDarwin,
    }:
    let
      inherit (nixpkgs) lib;
      eachSystem = lib.genAttrs [
        "aarch64-darwin"
        "x86_64-darwin"
        "aarch64-linux"
        "x86_64-linux"
      ];
    in
    {
      nixosModules.default = import ./module.nix { darwin = false; };
      darwinModules.default = import ./module.nix { darwin = true; };
      packages = eachSystem (
        system:
        let
          input = if lib.hasSuffix "-darwin" system then nixpkgsDarwin else nixpkgs;
          trix = input.legacyPackages.${system}.callPackage ./package.nix { };
        in
        {
          inherit trix;
          default = trix;
        }
      );
      apps = eachSystem (system: {
        default = {
          type = "app";
          program = lib.getExe self.packages.${system}.trix;
          meta.description = self.packages.${system}.trix.meta.description;
        };
      });
      checks = eachSystem (system: {
        inherit (self.packages.${system}) trix;
      });
    };
}
