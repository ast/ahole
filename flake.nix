{
  description = "ahole — send a file or a directory to a friend, peer to peer";

  inputs = {
    # Pinned to the same channel as this machine's system, so the toolchain and
    # the musl cross compiler come straight out of the local nix store. When
    # this flake is consumed from a NixOS flake that sets
    # inputs.nixpkgs.follows, that override governs instead, and this pin only
    # applies to standalone `nix build` / `nix develop` in this repo.
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      # The package is portable, so it is offered everywhere the crate is known
      # to build: CI compiles and runs the end-to-end tests on Linux and macOS.
      # The dev shell below is x86_64-linux only, because the static-binary
      # cross compiler it carries is.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];

      # flake-utils would buy exactly this one line, at the price of an extra
      # input in every downstream lock.
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # For `ahole --version`. A flake knows its own commit and when that
      # commit was made, which stands in for the build time: the build stays
      # reproducible, and the date still says how old the binary is.
      buildInfo = {
        gitHash = self.shortRev or self.dirtyShortRev or "unknown";
        buildTime =
          let
            d = self.lastModifiedDate;
            part = start: len: builtins.substring start len d;
          in
          "${part 0 4}-${part 4 2}-${part 6 2}T${part 8 2}:${part 10 2}:${part 12 2}Z";
      };

      devSystem = "x86_64-linux";
      target = "x86_64-unknown-linux-musl";
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          ahole = pkgs.callPackage ./nix/package.nix buildInfo;
        in
        {
          inherit ahole;
          default = ahole;
        }
      );

      # The bridge into a NixOS flake: an overlay registered in any NixOS
      # module makes `pkgs.ahole` available to environment.systemPackages and,
      # with home-manager's useGlobalPkgs, to home.packages as well.
      overlays.default = final: _prev: {
        ahole = final.callPackage ./nix/package.nix buildInfo;
      };

      devShells.${devSystem} =
        let
          pkgs = import nixpkgs {
            system = devSystem;
            overlays = [ (import rust-overlay) ];
          };

          # nixpkgs' own rustc ships std for this machine only, and its
          # musl-cross rustc ships std for musl only — neither can build a musl
          # binary on its own, because the proc macros in the dependency tree
          # have to be compiled for the host. rust-overlay gives one toolchain
          # that holds both.
          toolchain = pkgs.rust-bin.stable.latest.default.override {
            targets = [ target ];
            extensions = [
              "rust-src"
              "rust-analyzer"
            ];
          };

          # `ring` compiles C, and linking statically needs musl's libc.a, so
          # the build wants a C toolchain aimed at musl as well as the Rust one.
          muslCc = pkgs.pkgsCross.musl64.stdenv.cc;
          muslPrefix = muslCc.targetPrefix;

          buildStatic = pkgs.writeShellScriptBin "build-static" ''
            set -euo pipefail
            cd "$(git rev-parse --show-toplevel 2>/dev/null || echo .)"
            cargo build --release --target ${target} "$@"
            binary="target/${target}/release/ahole"
            echo
            echo "$binary"
            ls -lh "$binary" | awk '{print "  size:  " $5}'
            file "$binary" | sed 's/^[^:]*: /  type:  /'
          '';
        in
        {
          default = pkgs.mkShell {
            packages = [
              toolchain
              muslCc
              buildStatic
              pkgs.file
              pkgs.git
            ];

            # Only the musl target is steered here; plain `cargo build` and
            # `cargo test` keep building for this machine as usual.
            env = {
              CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${muslCc}/bin/${muslPrefix}cc";
              CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS = "-C target-feature=+crt-static";
              CC_x86_64_unknown_linux_musl = "${muslCc}/bin/${muslPrefix}cc";
              AR_x86_64_unknown_linux_musl = "${muslCc.bintools}/bin/${muslPrefix}ar";
            };

            shellHook = ''
              echo "ahole dev shell — cargo $(cargo --version | cut -d' ' -f2), musl target ready"
              echo "  build-static    static binary for a friend (target/${target}/release/ahole)"
            '';
          };
        };

      # `nix fmt`. nixfmt-tree is nixfmt behind treefmt: bare nixfmt formats only
      # the files it is handed, and `nix fmt` no longer hands it any.
      formatter = forAllSystems (pkgs: pkgs.nixfmt-tree);
    };
}
