# The native Linux build: the daemon and the ZGUI window, linked against
# nixpkgs' libplacebo. This is the same binary `cargo build -p siphon-ui -p
# daemon` produces on a Fedora box with the -devel packages installed; the
# point of the derivation is that it needs none of them.
#
# Three derivations, so that editing one crate does not redo the others:
# the dependency layer, `siphon` on top of it, and `siphon-daemon` on top of
# the same artifacts. `nix run` sees the joined tree.
{
  lib,
  cargoLib,
  rustPlatform,
  pkg-config,
  clang,
  symlinkJoin,
  libplacebo,
  ffmpegLgpl,
  alsa-lib,
  vulkan-headers,
  libxkbcommon,
  fontconfig,
  wayland,
  python3,
  version,
  sources,
  cargoSrc,
}:

let
  nativeBuildInputs = [
    pkg-config
    rustPlatform.bindgenHook
    # `libplacebo-sys` asks the clang driver for its resource directory: the
    # distro libclang it prefers cannot derive it from its own path.
    clang
    # `stylo`'s build script regenerates its property tables with Python; it
    # runs `python3` from PATH and vendors MarkupSafe for the templates.
    python3
  ];

  buildInputs = [
    libplacebo
    # The UI's video path (`notes/video-decode.md`): libavcodec/libavutil/
    # libswresample headers for the bindings and the shared libraries to
    # link. LGPL only — see `ffmpegLgpl` in the flake. cpal's ALSA backend
    # resolves its `alsa.pc` through pkg-config for audio output.
    ffmpegLgpl
    alsa-lib
    vulkan-headers
    # zgui's text stack resolves system fonts through fontconfig, and the
    # Wayland driver needs xkbcommon. wgpu is only a build-time dependency of
    # the renderer crate; the swapchain itself is libplacebo's.
    fontconfig
    libxkbcommon
    wayland
  ];

  commonArgs = {
    pname = "siphon";
    inherit version;
    src = cargoSrc;

    # The tests bind loopback sockets and read the built `captures/servermock`
    # fixtures, neither of which exists in the sandbox.
    doCheck = false;

    inherit nativeBuildInputs buildInputs;

    cargoVendorDir = cargoLib.vendorDeps;
    # `video` is the UI's decode path, on for this derivation (and the
    # clippy check on the same artifacts) and off everywhere else: the
    # Windows build has no FFmpeg yet, and a plain `cargo` build on a box
    # without the headers compiles the stub instead of failing.
    cargoExtraArgs = "--locked --features siphon-ui/video";

    env = {
      # `build.rs` downloads Chillax unless this names a copy (see nix/sources.nix).
      SIPHON_CHILLAX_TTF = sources.chillaxTtf;
      # The project baseline is x86-64-v3 (AVX2/FMA era), matching the
      # Windows payload's `cpu` choice in msvc.nix and the repo's
      # .cargo/config.toml for local builds.
      RUSTFLAGS = "-C target-cpu=x86-64-v3";
      CFLAGS = "-march=x86-64-v3";
      CXXFLAGS = "-march=x86-64-v3";
    };
  };

  deps = cargoLib.mkDeps commonArgs;

  # Select the same package set the dependency layer was built from. Cargo
  # unifies features per invocation, so `-p siphon-ui` alone would resolve a
  # smaller feature set than the workspace build did (compio's `macros` and
  # `signal`, for instance), give those crates a new metadata hash and rebuild
  # them instead of reusing the layer. `--bin` keeps the target filter, though:
  # only the executable this derivation ships is compiled and linked, and crane
  # installs just that from the build log.
  mkBin =
    {
      pname,
      exe,
    }:
    cargoLib.mkBin {
      inherit commonArgs deps pname;
      cargoExtraArgs = "--workspace --bin ${exe}";
    };
in
{
  # The dependency layer on its own, so CI can cache exactly it.
  inherit deps;

  # What a shell needs to compile this tree; `devshell.nix` adds the libraries
  # that are only needed at run time.
  inherit nativeBuildInputs buildInputs;

  package = symlinkJoin {
    name = "siphon-${version}";
    paths = [
      (mkBin {
        pname = "siphon";
        exe = "siphon";
      })
      (mkBin {
        pname = "siphon-daemon";
        exe = "siphon-daemon";
      })
    ];
    meta = {
      description = "Siphon daemon and UI (Linux)";
      homepage = "https://github.com/Ozeniken/siphon";
      license = lib.licenses.mit;
      mainProgram = "siphon";
      platforms = [ "x86_64-linux" ];
    };
  };

  # The lint CI runs, on the same dependency artifacts the binaries use.
  clippy = cargoLib.mkClippy {
    inherit commonArgs deps;
    pname = "siphon";
  };
}
