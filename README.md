# Siphon

A desktop app for Twitch that you leave running instead of a dozen browser tabs.
It keeps the channels you follow in one list and handles the rest:

- **Record** — keep a copy of a broadcast while it airs, ready to rewatch.
- **Notify** — know the moment a channel goes live or changes its title with <5 second latency, better than Chatterino or Twitch itself.
- **Multi-view** — watch several streams at once and sync the same moment
  across them, so every perspective of an event lines up.
- **Watch streaks** — keep the streak alive for the channels you follow.
- **Channel points** — automatically claim channel point drops in the background.

With an insanely low idle usage of < 10 MB.

![The Siphon window: a channel list with live rows, per-channel notification toggles and a filter bar](assets/siphon-channels.png)

## Windows

The Windows build uses the dynamic MSVC runtime: the UCRT is part of Windows
10/11, and the [Microsoft Visual C++ 2015-2022 Redistributable
(x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe) provides the VCRuntime
and C++ runtime. The installer downloads and installs it when it is missing
(one UAC prompt); the portable zip expects it to be present. Nothing is bundled
with either artifact.

## License

Licensed under either of

- Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license, ([LICENSE-MIT](LICENSE-MIT))

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this project by you, as defined in the Apache-2.0 license,
shall be dual licensed as above, without any additional terms or conditions.

### Third party

`crates/daemon/src/media/h264.rs` and `aac.rs` are ported from
[mediacommon](https://github.com/bluenviron/mediacommon) and
[gortsplib](https://github.com/bluenviron/gortsplib) (MIT, Copyright (c) 2023
and 2020 aler9); `crates/daemon/src/media/dvr.rs` ports the DVR playlist
discovery from [twitch-dlp](https://github.com/DmitryScaletta/twitch-dlp) (MIT,
Copyright (c) DmitryScaletta).

The window links [libplacebo](https://github.com/haasn/libplacebo)
(LGPL-2.1-or-later) statically; its sources and the pinned flake that builds it
are in this repository. Every third-party license text ships beside the
binaries, listed in `THIRD-PARTY-NOTICES.txt` and opened by the tray's
**Third-party licenses** entry:

| component | license | text |
|---|---|---|
| libplacebo | LGPL-2.1-or-later | `LICENSE-libplacebo.txt` |
| shaderc | Apache-2.0 | `LICENSE-shaderc.txt` |
| glslang | BSD-style (see the text) | `LICENSE-glslang.txt` |
| SPIRV-Tools | Apache-2.0 | `LICENSE-SPIRV-Tools.txt` |
| SPIRV-Headers | Apache-2.0 / MIT | `LICENSE-SPIRV-Headers.txt` |
| fast_float | Apache-2.0 | `LICENSE-fast_float.txt` |
| Vulkan-Headers | Apache-2.0 | `LICENSE-Vulkan-Headers.txt` |

Archivo is bundled under the SIL Open Font
License ([`crates/ui/fonts/Archivo-OFL.txt`](crates/ui/fonts/Archivo-OFL.txt));
colour emoji come from the platform's emoji face. Chillax is fetched at build
time under the ITF Free Font License and is not redistributed.
