# ahole

Send a file or a directory to another machine, peer to peer. `ahole` is a small
command-line tool in the spirit of magic-wormhole, built on
[iroh](https://iroh.computer) and `iroh-blobs`.

```
$ ahole send holiday/
imported directory /home/alice/holiday — 3 file(s), 2.38 MiB in 412 ms

ahole recv blobabscggzb4vjuyrv37tkbdsb7dbxwd7buwa2gogedij4wiofpwxs4uaiy…

sent 2.38 MiB to ecd912629d in 1 second
```

```
$ ahole recv blobabscggzb4vjuyrv37tkbdsb7dbxwd7buwa2gogedij4wiofpwxs4uaiy…
  holiday/notes.txt  19 B
  holiday/raw/IMG_1.jpg  1.91 MiB
  holiday/raw/IMG_2.jpg  488.28 KiB
3 file(s), 2.38 MiB into /home/bob/downloads
received 2.38 MiB
```

The sender prints a ticket; the receiver runs `ahole recv` with it. The two
machines can be behind different NATs: they meet through a relay and switch to
a direct connection when hole punching succeeds. No account or configuration is
needed.

## Installation

### Prebuilt binaries

The [releases page](../../releases) has binaries for macOS (Apple silicon and
Intel) and Linux (x86_64 and arm64, statically linked), with a `SHA256SUMS`
file alongside them.

```
tar xzf ahole-aarch64-apple-darwin.tar.gz
./ahole-aarch64-apple-darwin/ahole --version
```

The macOS binaries are not signed with an Apple developer certificate, so
Gatekeeper blocks a downloaded copy until the quarantine attribute is removed:

```
xattr -d com.apple.quarantine ahole-aarch64-apple-darwin/ahole
```

### From source

```
cargo build --release
```

The binary is written to `target/release/ahole`. A stable Rust toolchain with
support for the 2024 edition is required.

### Nix

The repository is a flake that exports the package for Linux and macOS:

```
nix run github:ast/ahole -- send ./some-dir
nix profile install github:ast/ahole
```

On NixOS, add the flake as an input and register its overlay. This makes
`pkgs.ahole` available throughout the configuration, including in home-manager
when it runs with `useGlobalPkgs = true`:

```nix
# flake.nix
inputs.ahole = {
  url = "github:ast/ahole";
  inputs.nixpkgs.follows = "nixpkgs";
};

# in any NixOS module, with inputs in scope
nixpkgs.overlays = [ inputs.ahole.overlays.default ];
environment.systemPackages = [ pkgs.ahole ];   # or home.packages
```

The Nix package is a regular dynamically linked build. The static binaries on
the releases page are built separately; see [Development](#development).

## Usage

```
ahole send <PATH> [--serve] [--ticket-only] [-j JOBS] [--store-dir DIR]
ahole recv <TICKET> [--to DIR] [--overwrite]
```

`send` exits once one receiver has fetched everything. `recv` writes into the
current directory unless `--to` names another.

| Option | Applies to | Description |
| --- | --- | --- |
| `--serve` | `send` | Keep serving after the first transfer, until interrupted. |
| `--ticket-only` | `send` | Print only the bare ticket on stdout, for scripts. The closing summary goes to stderr. |
| `-j`, `--jobs <N>` | `send` | Number of files to import in parallel. Defaults to the number of cores. |
| `--store-dir <DIR>` | `send` | Location of the temporary blob store. Must not exist yet. Defaults to a hidden directory beside the data. |
| `--to <DIR>` | `recv` | Directory to write into. Defaults to the current directory. |
| `--overwrite` | `recv` | Replace files that already exist. |
| `--relay <URL\|n0\|none>` | both | Relay to use. Also read from `IROH_RELAY`. Defaults to `n0`. |
| `--relay-token <TOKEN>` | both | Bearer token for a private relay. Also read from `IROH_RELAY_TOKEN`. |
| `--no-progress` | both | Do not draw progress bars. |
| `-v`, `--verbose` | both | Print per-file hashes and transfer rates. |

Progress bars are drawn on stderr, so stdout can be piped. `RUST_LOG` controls
diagnostic logging, for example `RUST_LOG=iroh=debug`.

### Relays

By default `ahole` uses the public relays operated by
[Number 0](https://iroh.computer), which need no account. `--relay none`
disables relays entirely; the ticket then carries only direct addresses, which
is sufficient on a local network.

To use a private [iroh relay](https://github.com/n0-computer/iroh), set it on
both ends:

```sh
export IROH_RELAY=https://relay.example./
export IROH_RELAY_TOKEN=…        # only if the relay uses access.shared_token
```

A ticket contains the sender's relay URL, so the receiver must be able to reach
that relay as well, and needs the token if the relay requires one. If a relay
rejects the connection, `ahole` reports the reason and the endpoint id to add
to the relay's allowlist.

## Security

- **The ticket is the only secret.** Anyone who holds it can fetch the data for
  as long as the sender is running. Share it over a channel you trust.
- **Connections are encrypted end to end** by iroh, including when traffic
  passes through a relay.
- **Content is verified.** Data is checked against its BLAKE3 hash as it
  streams, so a corrupted or tampered transfer fails instead of being written.
- **File names are not trusted.** They are chosen by the sender, so `recv`
  validates every path component and refuses names that would leave the target
  directory, collide with each other, or replace an existing file (unless
  `--overwrite` is given).

## How it works

`send` imports the path into a temporary `iroh-blobs` store, hashing every file
with BLAKE3, and groups the files into a *collection*: a list of (name, hash)
pairs, so names and sizes travel with the data. A single file is sent as a
collection of one. The files are not copied; the store reads them in place and
keeps only the hash trees, so importing 1 GiB takes about a second.

The ticket is the collection's root hash plus the sender's address. `recv`
dials the sender, asks for the size of every file, fetches the two small blobs
that carry the names, and prints the listing before downloading any payload. It
then downloads and verifies the data in its own temporary store inside the
target directory, and renames each finished file into place, so a file appears
under its final name complete or not at all.

The sender follows the provider's event stream to draw its progress bars and to
detect when one receiver has been sent every file and has disconnected, which
is how it knows to exit.

Both sides remove their temporary store on exit, including on ctrl-c and
`SIGTERM`. Each store holds a lock file that its owner keeps locked, which is
how a later run recognises and removes a store left behind by a killed one.

The wire protocol is stock iroh: `iroh_blobs::ALPN`, the `BlobsProtocol`
handler, the standard collection format and `BlobTicket`. Tickets are
compatible with [sendme](https://github.com/n0-computer/sendme) in both
directions.

## Limitations

- Transfers do not resume. An interrupted receive starts over.
- Files must not change while they are being served. The sender checks every
  two seconds and stops with an error naming the first file that was changed
  or deleted.
- Only regular files are sent. Symlinks are skipped and empty directories are
  not recreated.
- File names must be valid UTF-8.
- A process that is killed outright (`SIGKILL`) leaves its `.ahole-send-*` or
  `.ahole-recv-*` directory behind. The next `ahole` run in the same directory
  removes it.

## Development

With [direnv](https://direnv.net) and Nix, entering the directory starts a
shell with the toolchain (run `direnv allow` once); `nix develop` does the same
without direnv. The shell also puts `target/release` on `PATH`. Without Nix, a
stable Rust toolchain is enough for everything except the static musl build.

```
cargo test                    # unit tests and end-to-end tests
cargo clippy --all-targets
cargo fmt --all --check
build-static                  # static musl binary (Nix shell, x86_64-linux)
nix fmt                       # format the Nix files
```

The end-to-end tests run the real binary on both ends with `--relay none`, so
they use only loopback. `nix build` runs them too.

To use a private relay while developing, put its settings in `.env.local`,
which is ignored by git and loaded by `.envrc`:

```sh
IROH_RELAY=https://relay.example./
IROH_RELAY_TOKEN=…
```

### Nix layout

The package is defined in `nix/package.nix` and builds with the Rust toolchain
of whichever nixpkgs it is called from. The flake's `packages` output and its
overlay both use that file.

The dev shell is x86_64-linux only and takes its toolchain from
[rust-overlay](https://github.com/oxalica/rust-overlay) instead. A static
binary needs a single toolchain with standard libraries for both the host
(for proc macros) and the musl target, which nixpkgs' own `rustc` does not
provide. Only the musl target is configured through the shell's environment;
plain `cargo build` and `cargo test` build for the host as usual.

### Releases

Pushing a `v*` tag runs the release workflow, which builds the four binaries
and publishes them with checksums.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
