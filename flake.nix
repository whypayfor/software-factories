{
  description = "Software Factories development shell";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo rustc clippy rustfmt rust-analyzer
            postgresql_17
            firecracker
            e2fsprogs
            nodejs_22
            pnpm
            playwright-driver.browsers
          ];
          # `scripts/dev-db` starts a throwaway Postgres under ./.sf/pg.
          SF_TEST_DATABASE_URL = "postgres:///sf_test?host=/tmp/sf-pg";
          PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers}";
          PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD = "1";
        };
      });
    };
}
