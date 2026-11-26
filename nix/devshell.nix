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
}
