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
            mold
            postgresql_17
            firecracker
            e2fsprogs
            crane
            nodejs_22
            pnpm
            playwright-driver.browsers
            python313
            uv
          ];
          shellHook = ''
            if [[ "''${NIX_BUILD_TOP:-}" == */nix-shell.* ]] && rmdir "$NIX_BUILD_TOP" 2>/dev/null; then
              export TMPDIR="''${NIX_BUILD_TOP%/*}"
              export TMP="$TMPDIR" TEMP="$TMPDIR" TEMPDIR="$TMPDIR"
              unset NIX_BUILD_TOP
              rmdir "$TMPDIR/nix-develop-$$-"* 2>/dev/null || true
            fi
            export SF_TEST_DATABASE_URL="''${SF_TEST_DATABASE_URL:-postgres:///sf_test?host=/tmp/sf-test-pg}"
            if [ "$(git rev-parse --path-format=absolute --git-dir 2>/dev/null)" != "$(git rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" ]; then
              export CARGO_INCREMENTAL="''${CARGO_INCREMENTAL:-0}"
            fi
          '';
          CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
          CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
          SF_STATIC_GLIBC = "${pkgs.glibc.static}";
          PLAYWRIGHT_BROWSERS_PATH = "${pkgs.playwright-driver.browsers}";
          PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD = "1";
        };
      });
      packages.x86_64-linux =
        let pkgs = nixpkgs.legacyPackages.x86_64-linux;
        in {
          guest-kernel = pkgs.callPackage ./nix/guest-kernel { };
        };
    };
}
