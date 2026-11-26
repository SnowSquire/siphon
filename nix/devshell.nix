# A shell with the same toolchain the Linux package builds with, plus the
# runtime libraries the window needs under `nix run`. Building and running on
# Fedora with the distro's -devel packages is still the normal dev loop; this
# exists so a machine without them can build, and so the flake's own inputs can
# be checked without a full build.
#
# The compile-time inputs are the Linux package's own, so the shell cannot drift
# from what the derivation builds with.
{
  lib,
  mkShell,
  rustToolchain,
  libclang,
  vulkan-loader,
  libGL,
  nixfmt,
  sources,
  linux,
}:

mkShell {
  nativeBuildInputs = [
    # The same rust-lang build the packages use, Windows target included.
    rustToolchain
    libclang
    nixfmt
  ]
  ++ linux.nativeBuildInputs;

  # `linux.buildInputs` plus the two libraries that only matter at run time.
  buildInputs = linux.buildInputs ++ [
    vulkan-loader
    libGL
  ];

  env = {
    SIPHON_CHILLAX_TTF = sources.chillaxTtf;
    LIBCLANG_PATH = "${lib.getLib libclang}/lib";
    # `ash` loads vulkan-1.so at run time, and the window needs a driver.
    LD_LIBRARY_PATH = lib.makeLibraryPath (
      linux.buildInputs
      ++ [
        vulkan-loader
        libGL
      ]
    );
  };

  # Compiler caching, when this machine has one. `kache init` writes its shims
  # to ~/.local/lib/kache/shims; putting them first makes the C/C++ compiles
  # build scripts run go through the cache too (rustc already does, from
  # ~/.cargo/config.toml). kache dispatches on argv[0] and re-resolves the real
  # compiler further down PATH, so this shell's clang and its wrapper flags are
  # unchanged. No kache on the machine means no directory and no change, and
  # `nix build` never sees any of this: its sandbox has no $HOME, so neither the
  # shims nor the cargo config exist there.
  shellHook = ''
    kache_shims="''${KACHE_SHIMS:-$HOME/.local/lib/kache/shims}"
    if [ -d "$kache_shims" ]; then
      case ":$PATH:" in
        *":$kache_shims:"*) ;;
        *) PATH="$kache_shims:$PATH" ;;
      esac
    fi
  '';
}
