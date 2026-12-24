{
  description = "trowser development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    cargoMacheteSrc = {
      url = "github:BSteffaniak/cargo-machete/ignored-dirs";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      cargoMacheteSrc,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };
        # Latest stable, matching bmux and MoosicBox, which track current Rust.
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "clippy"
            "rust-analyzer"
            "rust-src"
            "rustfmt"
          ];
        };
        cargoMachete = pkgs.rustPlatform.buildRustPackage {
          pname = "cargo-machete";
          version = "ignored-dirs";
          src = cargoMacheteSrc;
          cargoLock = {
            lockFile = "${cargoMacheteSrc}/Cargo.lock";
          };
          doCheck = false;
        };
        # LLVM's tools of the same Rust release (rustc's own LLVM). Kept out of the dev
        # shell's toolchain; only llvm-profdata and llvm-strip are put on its PATH, for
        # release build flavours (packages/flavour): `speed` merges its training profiles
        # with llvm-profdata, `lean` strips with llvm-strip.
        llvmTools = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "llvm-tools-preview" ];
        };
        llvmProfileTools = pkgs.runCommand "llvm-profile-tools" { } ''
          mkdir -p $out/bin
          for tool in llvm-profdata llvm-strip; do
            ln -s ${llvmTools}/lib/rustlib/*/bin/$tool $out/bin/$tool
          done
        '';
        # The tools release build flavours need: llvm-profdata and llvm-strip, and callgrind
        # for `lean` builds' training.
        flavourTools = [
          llvmProfileTools
        ]
        ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.valgrind ];
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };
        # trowser as a release build flavour (packages/flavour): `speed` (profile-guided,
        # trained on trowser's own pages), `lean` (hot-code ordering; Linux) or `plain`. A
        # flavour that cannot be made falls back to plain with a warning in the build log;
        # `trowser --version` names what the build became.
        mkTrowser =
          flavour:
          rustPlatform.buildRustPackage {
            pname = "trowser";
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;
            src = ./.;
            cargoLock = {
              lockFile = ./Cargo.lock;
              allowBuiltinFetchGit = true;
            };
            nativeBuildInputs = flavourTools ++ [ pkgs.pkg-config ];
            buildInputs = [
              pkgs.openssl
            ]
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [ pkgs.libiconv ];
            buildPhase = ''
              runHook preBuild
              export HOME="$TMPDIR"
              export CARGO_BUILD_JOBS="$NIX_BUILD_CORES"
              cargo run --locked -p trowser_flavour -- --flavour ${flavour} \
                --install "$TMPDIR/trowser"
              runHook postBuild
            '';
            installPhase = ''
              runHook preInstall
              install -Dm755 "$TMPDIR/trowser" "$out/bin/trowser"
              runHook postInstall
            '';
            doCheck = false;
            meta.mainProgram = "trowser";
          };
      in
      {
        packages = {
          default = mkTrowser "speed";
          trowser = mkTrowser "speed";
          trowser-speed = mkTrowser "speed";
          trowser-lean = mkTrowser "lean";
          trowser-plain = mkTrowser "plain";
        };
        devShells.default = pkgs.mkShell {
          buildInputs =
            with pkgs;
            [
              rustToolchain
              cargo-deny
              cargoMachete
              pkg-config
              openssl
              fish
              git
            ]
            ++ flavourTools
            ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isDarwin [
              libiconv
            ];

          shellHook = ''
            echo "trowser development environment loaded"
            echo "Available tools:"
            echo "  - cargo ($(cargo --version))"
            echo "  - rustc ($(rustc --version))"
            echo "  - clippy ($(cargo clippy --version))"
            echo "  - cargo-deny ($(cargo deny --version))"
            echo "  - cargo-machete ($(cargo machete --version))"

            # Only exec fish if we're in an interactive shell (not running a command)
            if [ -z "$IN_NIX_SHELL_FISH" ] && [ -z "$BASH_EXECUTION_STRING" ]; then
              case "$-" in
                *i*) export IN_NIX_SHELL_FISH=1; exec fish ;;
              esac
            fi
          '';
        };
      }
    );
}
