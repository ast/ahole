# The ahole binary as a plain nixpkgs derivation: one crate, one binary, built
# against this machine's libc.
#
# This is deliberately not the static musl build the dev shell's `build-static`
# produces. That one exists to be copied to a friend who has no nix; this one
# exists to go into a NixOS or home-manager profile, where a dynamically linked
# binary out of the store is the right shape.
#
# Kept callPackage-able in its own file rather than inlined in flake.nix so the
# flake's `packages`, the overlay, and any bare
# `pkgs.callPackage ./nix/package.nix { }` all get the same derivation from the
# same source of truth.
{
  lib,
  rustPlatform,
  # What `ahole --version` reports beside the version number. The build has no
  # .git to ask and no business reading the clock, so the flake passes both
  # in from its own metadata; a bare callPackage gets "unknown".
  gitHash ? "unknown",
  buildTime ? "unknown",
}:

rustPlatform.buildRustPackage {
  pname = "ahole";
  # Read from the crate, so a release bumps one file and not two.
  version = (lib.importTOML ../Cargo.toml).package.version;

  # An explicit allow-list, not `../.`. target/ is hundreds of megabytes
  # against a few dozen kilobytes of source: inside a flake git already hides
  # it, but `pkgs.callPackage` against a plain path -- which the overlay makes
  # possible -- has no such protection. Leaving flake.nix, README.md, .envrc
  # and .github/ out also means editing them never invalidates a Rust build
  # that has to compile the whole iroh stack.
  #
  # tests/ is in, because doCheck below runs it.
  #
  # lib.fileset over lib.cleanSourceWith: an allow-list of paths cannot
  # silently start matching something new. lib.fileset.gitTracked was rejected
  # -- it needs a .git directory, absent once this flake is an input.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../build.rs
      ../src
      ../tests
    ];
  };

  # The committed lockfile is the source of truth, so there is no cargoHash to
  # bump. No outputHashes either: every source in Cargo.lock is crates.io, and
  # that attribute exists only for git dependencies.
  cargoLock.lockFile = ../Cargo.lock;

  # Read by build.rs.
  env = {
    AHOLE_GIT_HASH = gitHash;
    AHOLE_BUILD_TIME = buildTime;
  };

  # Nothing to declare in nativeBuildInputs or buildInputs. The only crate here
  # that touches C is `ring`, which compiles its own sources with cc and needs
  # no more than stdenv's compiler -- no pkg-config, no openssl, no bindgen.
  # rustls picks ring rather than aws-lc, and on darwin security-framework
  # links frameworks that stdenv already provides.

  # doCheck is left at its default true. The end-to-end tests in tests/e2e.rs
  # drive the real binary with `--relay none`, so both endpoints dial each
  # other over loopback and nothing wants the network the sandbox does not
  # have. The Darwin sandbox denies even loopback unless asked, hence:
  __darwinAllowLocalNetworking = true;

  # No installShellFiles/postInstall: the CLI has no `completions` subcommand
  # to generate them from.

  meta = {
    description = "Send a file or directory to a friend, peer to peer, over iroh";
    homepage = "https://github.com/ast/ahole";
    license = with lib.licenses; [
      mit
      asl20
    ];
    # Nothing here is Linux-specific -- iroh, tokio and redb are all portable,
    # and CI builds and tests macOS on every push.
    platforms = lib.platforms.unix;
    mainProgram = "ahole";
  };
}
