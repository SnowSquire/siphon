# The notices that ship with the payload. Every crate the build vendors is in
# `cargoLib.vendorDeps`, so the list is generated from the same bytes the
# binaries were compiled from rather than from a checked-in snapshot that can
# drift. The ported (non-crate) code is a fixed list inside the generator.
#
# MIT and BSD require the copyright and permission notices to accompany every
# copy, Apache-2.0 the license and any NOTICE, and MPL-2.0 a pointer to the
# source; one text file beside the executables is what satisfies all three.
{
  lib,
  runCommandLocal,
  python3,
  cargoLib,
  version,
}:
runCommandLocal "siphon-third-party-notices-${version}"
  {
    nativeBuildInputs = [ python3 ];
  }
  ''
    mkdir -p $out
    python3 ${./third-party-notices.py} \
      --vendor ${cargoLib.vendorDeps} \
      --version ${lib.escapeShellArg version} \
      --output $out/THIRD-PARTY-NOTICES.txt
  ''
