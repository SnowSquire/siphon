# The cargo plumbing both platforms share: the vendored sources, the dependency
# layer, a binary on top of it, and the lint.
#
# `pname` here is the *project* name, not the output name: crane appends
# `-deps` and `-clippy` itself, so `siphon` becomes `siphon-deps-0` and
# `siphon-clippy-0.5.1`. A platform supplies the rest of `commonArgs` — its
# inputs, environment and target — plus, on Windows, an install hook.
{
  lib,
  craneLib,
  cargoHashes,
  depsSrc,
}:
{
  # Vendored from the versionless tree, so a release bump re-vendors nothing.
  vendorDeps = craneLib.vendorCargoDeps {
    src = depsSrc;
    outputHashes = cargoHashes;
  };

  # The dependency layer. Built from `depsSrc` at a fixed version, so it is
  # keyed on the dependency *set* rather than on the release version.
  mkDeps =
    commonArgs:
    craneLib.buildDepsOnly (
      commonArgs
      // {
        version = "0";
        src = depsSrc;
        doCheck = false;
        # `buildDepsOnly` would run `cargo check` before `cargo build`, and the
        # binaries only need the second pass. Replacing the check command leaves
        # the build line (and `cargoExtraArgs`) alone.
        cargoCheckCommand = "true";
      }
    );

  # One binary on top of the layer. `env` is merged over the platform's, and an
  # install hook replaces crane's log-driven one (the Windows PDB has to be
  # normalised beside the executable and then moved out of `bin/`).
  mkBin =
    {
      commonArgs,
      deps,
      pname,
      cargoExtraArgs ? "",
      env ? { },
      installPhaseCommand ? null,
    }:
    craneLib.buildPackage (
      commonArgs
      // {
        inherit pname;
        cargoArtifacts = deps;
        # Keep the platform's target and locking flags, and append this crate.
        cargoExtraArgs = lib.concatStringsSep " " (
          lib.filter (arg: arg != "") [
            (commonArgs.cargoExtraArgs or "")
            cargoExtraArgs
          ]
        );
        env = (commonArgs.env or { }) // env;
      }
      // lib.optionalAttrs (installPhaseCommand != null) {
        doNotPostBuildInstallCargoBinaries = true;
        inherit installPhaseCommand;
      }
    );

  # The workspace lint, on the same dependency artifacts the binaries use.
  mkClippy =
    {
      commonArgs,
      deps,
      pname,
    }:
    craneLib.cargoClippy (
      commonArgs
      // {
        inherit pname;
        cargoArtifacts = deps;
      }
    );
}
