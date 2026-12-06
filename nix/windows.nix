# The Windows payload: `siphon.exe`, `siphon-daemon.exe` and the release PDBs
# -- cross-built on Linux with clang-cl and lld-link. libplacebo's archive is
# linked into the UI, so the payload is two files and there is no DLL.
#
# Three derivations, so that editing one crate does not redo the others:
#
#   <pname>-deps     every dependency, from the committed lockfile
#   <pname>-ui       `siphon.exe` on top of those artifacts
#   <pname>-daemon   `siphon-daemon.exe` on top of the same artifacts
#
# Cargo remains the resolver -- crane only splits the invocation -- so feature
# unification, build scripts and `DEP_*` plumbing behave exactly as a plain
# `cargo build`.
{
  lib,
  cargoLib,
  python3,
  self,
  version,
  symlinkJoin,
  sources,
  msvc,
  cargoSrc,
  # The flavour in the store name: `siphon-windows` for the generic release,
  # `siphon-windows-zen4` for the one-machine build.
  pname ? "siphon-windows",
}:
let
  # The debug normalizer needs xxhash: lld derives the CodeView GUID with it.
  python = python3.withPackages (ps: [ ps.xxhash ]);

  # Baked in by `siphon-shared`, so `--version` names the commit the binary came
  # from. It goes on the binaries, not on `commonArgs`, because the dependency
  # layer must not change with the commit -- CI caches that layer under a key
  # made of its derivation hash, and it would never hit if every commit produced
  # a new dependency derivation. A modified tree says so.
  commit = self.dirtyRev or self.rev or "local";

  # Shared by the dependency layer and by each binary: the cross environment,
  # the shipped profile, and the vendored sources.
  commonArgs = {
    inherit pname version;
    src = cargoSrc;

    # The tests read `captures/`, which is not in the store.
    doCheck = false;

    # A PE file is not an ELF object: strip, patchelf and the fixup pass would
    # all mangle the payload or fail on it.
    dontFixup = true;

    # Vendored from the versionless tree: a release bump must not re-vendor
    # either. The dependency set is identical, only the members' version lines
    # are rewritten (see `depsSrc` in flake.nix).
    cargoVendorDir = cargoLib.vendorDeps;
    cargoExtraArgs = "--locked --target x86_64-pc-windows-msvc";

    nativeBuildInputs = msvc.nativeBuildInputs ++ [
      # `stylo`'s build script regenerates its property tables with Python; the
      # same interpreter (with xxhash) normalizes the PDB after the link.
      python
    ];

    env = msvc.env // {
      # The shipped binaries: whole-program LTO in one codegen unit. The
      # workspace's own release profile is the quick local one, for `cargo
      # build --release` on a dev box; this derivation is what gets released.
      CARGO_PROFILE_RELEASE_LTO = "fat";
      CARGO_PROFILE_RELEASE_CODEGEN_UNITS = "1";

      # Full debug info, dependency layer included. lld merges each rlib's
      # `.debug$S` into the PDB, so leaving the layer at line tables would make
      # every dependency frame in a release minidump a bare address — and a
      # minidump is a snapshot of the shipped image, so a different build's PDB
      # cannot stand in for it later.
      #
      # The data stays in the PDB: `strip = true` (Cargo.toml) still drops the
      # COFF symbol table, and on MSVC the CodeView data is a separate file.
      CARGO_PROFILE_RELEASE_DEBUG = "2";

      SIPHON_CHILLAX_TTF = sources.chillaxTtf;

      # lld stamps the wall clock into the COFF header and the debug directory
      # unless `SOURCE_DATE_EPOCH` says otherwise, and lld-link does read it.
      # Named here (the stdenv's fallback is the same date) so it cannot move
      # with nixpkgs, and equal to the epoch the installer's zips use.
      SOURCE_DATE_EPOCH = sources.sourceDateEpoch;
    };
  };

  deps = cargoLib.mkDeps commonArgs;

  # The install is spelled out instead of crane's log-driven default: the PDB
  # has to be normalized beside the executable and then moved out of `bin/`.
  # rustc links a temporary `symbols.o` from a per-invocation directory, and lld
  # records that path in the PDB it hashes into the CodeView GUID. The
  # normalizer pins the path, recomputes the GUID in both files and prints the
  # PDB it touched, so the pair is reproducible and still matches for a
  # debugger. The PDB is already beside the executable, which is where the
  # normalizer looks for it.
  installExe = exe: ''
    target=target/x86_64-pc-windows-msvc/release
    mkdir -p $out/bin $out/symbols
    pdb=$(${python}/bin/python3 ${./normalize-pe-debug.py} "$target/${exe}")
    cp "$target/${exe}" $out/bin/
    cp "$pdb" $out/symbols/
  '';

  # The binary derivations select the whole workspace, not one package: the
  # dependency layer was built that way, and Cargo unifies features across the
  # selected packages. Building `-p siphon-ui` alone would drop features the
  # daemon asks for (on Windows, `windows-sys`' `Win32_Security_Cryptography`),
  # change the metadata hash of every crate above them and throw away exactly
  # the artifacts the layer was supposed to provide. `--bin` keeps the target
  # filter, so only this derivation's executable is compiled and linked; the
  # install hook below copies it out.
  mkBin =
    {
      name,
      exe,
    }:
    cargoLib.mkBin {
      inherit commonArgs deps;
      pname = "${pname}-${name}";
      cargoExtraArgs = "--workspace --bin ${lib.removeSuffix ".exe" exe}";
      env = {
        SIPHON_COMMIT = commit;
      };
      installPhaseCommand = installExe exe;
    };

  ui = mkBin {
    name = "ui";
    exe = "siphon.exe";
  };

  daemon = mkBin {
    name = "daemon";
    exe = "siphon-daemon.exe";
  };
in
{
  # The dependency layer on its own, so CI can cache exactly it.
  inherit deps;

  # One output, as before: `bin/` holds the payload and `symbols/` the PDBs.
  package = symlinkJoin {
    name = "${pname}-${version}";
    paths = [
      ui
      daemon
    ];
    meta = {
      description = "Siphon daemon and UI (Windows x64, cross-built)";
      homepage = "https://github.com/Ozeniken/siphon";
      license = lib.licenses.mit;
      platforms = [ "x86_64-linux" ];
    };
  };

  # Linting runs in the same cross environment and on the same dependency
  # artifacts, so CI can gate on `nix build .#windows-clippy` instead of
  # setting up a second toolchain. `--all-targets` is crane's default; the
  # workspace root is what gets linted, not one package.
  clippy = cargoLib.mkClippy {
    inherit commonArgs deps pname;
  };
}
