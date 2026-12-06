# Nix package for notecrumbs: `nix-build` here, or import it from a NixOS
# config with `pkgs.callPackage "${src}/default.nix" {}`.
#
# Fonts, css, the logo and the default pfp are compiled in (include_bytes!),
# so the binary needs nothing from the source tree at runtime.
{ pkgs ? import <nixpkgs> {} }:

let
  inherit (pkgs) lib fetchurl rustPlatform pkg-config fontconfig freetype openssl;

  # skia-bindings 0.58 downloads prebuilt Skia (with pregenerated Rust
  # bindings) from github in build.rs. The sandbox has no network, so pin the
  # same archive here and hand it over as a file:// SKIA_BINARIES_URL. The
  # key is the skia-bindings repo hash plus target; it changes with the
  # skia-safe version or its features.
  skiaBinaries = fetchurl {
    url = "https://github.com/rust-skia/skia-binaries/releases/download/0.58.0/skia-binaries-3e3c012335c2258c0e10-x86_64-unknown-linux-gnu.tar.gz";
    sha256 = "1szp4vn36xyzhrslprjlmh2f85pf4842im96ah1zwgwlzmgl504b";
  };
in
rustPlatform.buildRustPackage {
  pname = "notecrumbs";
  version = "0.1.0";

  # Only what cargo reads; the checkout also holds nostrdb files, sockets
  # and build output that must stay out of the store.
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./assets
      ./fonts
    ];
  };

  cargoLock = {
    lockFile = ./Cargo.lock;
    outputHashes = {
      "egui_skia-0.4.0" = "sha256-nSsQ8AmyAdaxTZK6O3kUPyftavbyM8cHiVjN9b+NdO4=";
      "nostrdb-0.10.0" = "sha256-QN0AV1xCBT7ZgztcTYmVNyLnuyfWKS6RR+RVhcJboHE=";
      "nostr-0.44.1" = "sha256-QRh/YCDnqkZcGMJN8pZ9scW+lxEdgA4wSjyQ5AVwJaQ=";
    };
  };

  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ fontconfig freetype openssl ];

  SKIA_BINARIES_URL = "file://${skiaBinaries}";

  # skia-bindings documents file:// for SKIA_BINARIES_URL but 0.58 hands
  # every URL to ureq, which only speaks http. Read file:// from disk in the
  # vendored copy (cargoSetupPostUnpackHook made it writable), or the build
  # falls back to compiling Skia from source.
  preBuild = ''
    substituteInPlace "$NIX_BUILD_TOP/cargo-vendor-dir/skia-bindings-0.58.0/build_support/binary_cache/utils.rs" \
      --replace-fail 'let resp = ureq::get(url.as_ref()).call();' \
        'if let Some(path) = url.as_ref().strip_prefix("file://") { return std::fs::read(path); }
    let resp = ureq::get(url.as_ref()).call();'
  '';

  # The tests open nostrdb under target/test-dbs and some talk to fake
  # relays on localhost; they run in the repo's own CI, not in this build.
  doCheck = false;

  meta = {
    description = "Nostr OpenGraph renderer and personal/gateway note server";
    homepage = "https://github.com/damus-io/notecrumbs";
    license = lib.licenses.gpl3Only;
    mainProgram = "notecrumbs";
    platforms = [ "x86_64-linux" ];
  };
}
