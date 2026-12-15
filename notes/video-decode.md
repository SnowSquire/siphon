# Video decode

Where decoded frames come from, per OS, and how they reach libplacebo without a
copy. The renderer does not change: `pl_render_image` still draws one `pl_frame`
per video frame into the swapchain (`notes/linux-port.md` for the Windows and
Wayland chains).

**Decision: VA-API on Linux, D3D12 Video on Windows. Vulkan Video and D3D11VA
are not used.** The Windows half is deferred now that the DXGI chain (and the
D3D12 device/queue it owned) is gone; the measurements and the Linux path below
still stand.

## Vulkan Video is out

Measured on `shivering` (Intel N97, ADL-N `8086:46d1`, i915, Mesa 26.2.6,
Vulkan 1.4.354):

- ANV advertises a decode-capable queue family (`QUEUE_VIDEO_DECODE_BIT_KHR` is
  printed for it) and the `IMAGE_LAYOUT_VIDEO_DECODE_*` layouts, but **no**
  `VK_KHR_video_queue` / `VK_KHR_video_decode_h264|h265|av1` extension. The queue
  bit is core Vulkan 1.3; the codec extensions are what a decoder actually needs,
  and Mesa does not expose them for this GPU.
- `MESA_VK_ENABLE_VIDEO_DECODE=1` changes nothing (`notes/linux-port.md`
  recorded the same on 26.2.5).

That alone rules it out here. The wider argument holds too: Vulkan Video decode
would be a third backend to keep working per driver and per codec, on top of the
two the OS vendors already ship and test. Twitch is H.264, which both VA-API and
D3D11VA have covered since forever. The Vulkan decode path in the spike
(`crates/video/src/gpu.rs`, `hw.rs`, `AV_PIX_FMT_VULKAN`) went away with the
crate.

## The box decodes; Fedora's driver build does not

The earlier "this box cannot decode" was a packaging artifact, not hardware:

- Fedora's `libva-intel-media-driver` is the **free** build. `vainfo` lists only
  MPEG2, VP8, VP9 and JPEG, and FFmpeg's VA-API path dies with
  `No support for codec h264 profile 100`.
- RPM Fusion's `intel-media-driver` (nonfree) installs
  `/usr/lib64/dri-nonfree/iHD_drv_video.so`, which libva prefers. With it,
  `vainfo` reports H.264 Main/High/ConstrainedBaseline, HEVC Main/Main10/Main12
  and AV1 decode, and a test H.264 MPEG-TS decodes cleanly.
- Media engine state is healthy: GuC 70.49.4 and HuC 7.9.3 loaded and
  authenticated, VP9 hardware decode worked even under the free driver.

So the capability probe at startup must name the package, not just fail:
"install intel-media-driver from RPM Fusion" is the whole fix for a Fedora box.

## Linux: VA-API, imported by libplacebo

FFmpeg decodes into `AV_PIX_FMT_VAAPI` surfaces on `/dev/dri/renderD128`, and
libplacebo maps them itself:

- `pl_test_pixfmt_caps` accepts `AV_PIX_FMT_VAAPI`/`AV_PIX_FMT_DRM_PRIME` when the
  GPU's `import_caps.tex` has `PL_HANDLE_DMA_BUF`
  (`src/include/libplacebo/utils/libav.h`, `libav_internal.h:647`).
- `pl_map_avframe_derived` runs `av_hwframe_map(…, AV_PIX_FMT_DRM_PRIME,
  AV_HWFRAME_MAP_DIRECT)` on any other hwaccel format, then
  `pl_map_avframe_drm` creates one `pl_tex` per plane with
  `.import_handle = PL_HANDLE_DMA_BUF`, the layer's fourcc and
  `object->format_modifier` (`libav_internal.h:1165-1205`).
- `pl_avframe_params.tex` is only required for non-hwdec formats, so the VA-API
  path passes the frame alone; `pl_unmap_avframe` after the render returns it.

**Device prerequisites**, both already present on ANV here:
`VK_EXT_external_memory_dma_buf` and `VK_EXT_image_drm_format_modifier`, plus the
`drmFormatModifier` feature. libplacebo only advertises DMA_BUF import when
`vk->GetImageDrmFormatModifierPropertiesEXT` exists (`src/vulkan/gpu.c:315`), and
it can only be enabled at device creation — which the UI already controls through
the wgpu-hal create callback used to add the FFmpeg extensions.

Risks to check with real frames: iHD exports surfaces with vendor tiling
modifiers, and `pl_fmt_has_modifier` must accept them for NV12; a rejected
modifier fails the map, which the decoder must treat as "this backend cannot feed
the renderer", not as a broken frame.

## libav: yes, dynamically linked, LGPL accepted

The UI decodes through FFmpeg, behind `libplacebo-sys`'s `libav` feature, so a
UI-only build links no FFmpeg at all.

Two separate decisions were in play, and only one of them changes:

- **Patents — unchanged.** Hardware decode keeps the codec implementation in the
  GPU driver, which the vendor licenses. libavcodec still parses the bitstream,
  but a hand-written parser would be just as exposed, so nothing about the patent
  position moves either way.
- **LGPL — now accepted, because it is cheap to discharge.** The earlier plan
  avoided FFmpeg only to keep the license obligation off the Windows
  distribution. Keeping it is a one-time packaging cost: dynamic linking only
  (ship the FFmpeg DLLs unmodified beside the exe), the license text, and a
  pointer to the corresponding source. Static linking is the case that would
  force shipping object files for relinking — not doing that. Use an **LGPL
  shared** build (BtbN's `lgpl-shared`), never a "full" one: those link
  x264/x265 and make the whole distribution GPL.

What tipped it was effort, not law. Driving VA-API and D3D12 Video by hand still
means owning an H.264 parser, DPB and reference-list management — weeks of work
that buys nothing, since the licensing answer is the same either way. libavcodec
is the orchestration every player uses, and the `libav` feature keeps it out of
the binaries that do not play video.

## Windows: D3D12 Video

**Historical proposal, not the current plan.** It assumed `dxgi.rs` owned the
D3D12 device and the Vulkan import path; both were removed with DXGI. The
hardware measurements below are still valid, but the Windows decode path has to
be redesigned around the WSI chain.

D3D11VA was the first draft of this section and it was the wrong instinct: it
would make the Windows path *four* APIs (D3D11 decode, D3D12 swapchain, Vulkan
render, DXGI present) with two different interop flavors.

Measured on the Windows N97: the driver exposes D3D12 Video decode
(`ffmpeg -hwaccel d3d12va -hwaccel_output_format d3d12` decodes cleanly), so the
single backend we ship covers the hardware we have.

D3D12 Video is the coherent one, because `dxgi.rs` already owns everything it
needs:

- The D3D12 device is already created on the LUID-matched adapter
  (`D3D12CreateDevice` after `vulkan_luid`), and D3D12 resources are already
  imported into Vulkan by NT handle for the backbuffers
  (`ID3D12Resource::CreateSharedHandle` → `VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D12_RESOURCE_BIT`).
  Decoding into D3D12 means decode, present and import are one API above Vulkan.
- FFmpeg is built for exactly this: `AVD3D12VADeviceContext.device` accepts *our*
  `ID3D12Device` (no second device), and `heap_flags`/`resource_flags` on the
  device and frames context let the pool allocate with `D3D12_HEAP_FLAG_SHARED`,
  which is the one thing an exported texture must have.
- Frames arrive as `AVD3D12VAFrame { texture, subresource_index, sync_ctx }`,
  and `AVD3D12VASyncContext` is an `ID3D12Fence` + event + value — a real
  synchronization primitive, importable into Vulkan as a semaphore
  (`VK_KHR_external_semaphore_win32`, `D3D12_FENCE`), rather than the keyed mutex
  a shared D3D11 texture forces.
- Import per plane is the same call as the dmabuf path: NV12/P010 is two planes,
  two NT handles, `pl_tex_create(.import_handle = PL_HANDLE_WIN32, .shared_mem = {
  .handle, .stride_w, .offset })`.

**No fallback.** D3D12 Video decode has narrower driver coverage than D3D11VA —
old GPUs and some IGP drivers expose VA/D3D11 decode with no usable
`ID3D12VideoDevice`. That is reported at open time, not worked around: a second
backend is only written when a machine we actually run on needs it, and it would
be D3D12-only until then.

Binding caveat: check whether `ffmpeg-the-third` exposes
`AV_HWDEVICE_TYPE_D3D12VA` / `AVD3D12VADeviceContext`. If it does not, hand-roll
the structs the way `hw.rs` already does for `AVVulkanDeviceContext` — the fields
above are the whole contract, and `heap_flags` in particular is newer than some
bindings.

## Software decode stays refused

Unchanged: no libavcodec H.264/HEVC decode on licensing grounds. A codec the GPU
cannot decode in hardware means no video, reported at open time — never a silent
software fallback.

## Shape in the code

Not in a separate crate: the spike is gone (`notes/linux-port.md`). It lands in
`crates/ui` as `decode/`, picked by `#[cfg]` like `Chain`, not a trait object
(only one backend is ever linked):

| item | linux | windows |
|---|---|---|
| `HwDevice::open()` | VA-API on the render node | D3D12 Video on the swapchain's device |
| `frame → pl_frame` | `pl_map_avframe_ex` (+ libplacebo's DRM derivation) | NT handle per plane → `pl_tex_create` |
| `release()` | `pl_unmap_avframe` | signal/wait the D3D12 fence, unmap AVFrame |

Above the seam: demuxer, decoder, the stream clock from `player.rs`, and the
container-color fix-up (`player.rs` — HEVC overwrites `avctx->color_*` from a VUI
that says nothing while the container says BT.2020/PQ). Audio decode plus
`cpal` output lives in the same module (`AudioDecoder`, the ring and the
audio-master clock in `player.rs`).

## Milestones

1. `libplacebo-sys` Linux branch and the version shim, then a local libplacebo
   prefix (system 7.360.1 is below the hardcoded symbol; the shim removes the
   floor). libav support in libplacebo is unconditional when the headers are
   present, so nothing extra to enable.
2. Startup capability probe: VA-API profiles from FFmpeg plus libplacebo's
   `PL_HANDLE_DMA_BUF` import cap, with the RPM Fusion hint on failure.
3. Linux zero-copy path end to end: a captured TS file first, then a live channel
   off Riffle's media lane (`notes/riffle.md`).
4. Windows D3D12 Video on the existing device and import path, verified on the
   desktop against the Vulkan Video path it replaces.
5. Delete `crates/video`. (Done; the crate is gone.)

## Measured live (2026-12-14)

End to end on this box (ADL-N iGPU): a real Twitch 60 fps stream at 720p60
(anonymous-token variant cap) plays sustained at exactly 60.0 fps of puts
(300 frames per 5 s), 0 late, 0 seek-dropped, 0 producer drops, audio at
realtime with underruns confined to startup. A generated 1920x1080@60 mock
fixture (120×2 s TS segments through `servermock`) reaches the same steady
state at release speed — verified over a full 240 s fixture runway:
12227 puts vs 12224 presented (gap ≤5, the mapped frame in flight),
0 late / seek-dropped / feed / sample drops, underruns frozen at
their startup value (4) for the whole broadcast. Getting there took
three more fixes beyond the slot queue. The presented gap that
preceded the queue was put bursts landing between draws and
overwriting the one-deep slot unseen (measured: ~15–25 presented/s
against 60 puts/s). Slot eviction at segment bursts (gap 5528 by
run end) and a ~123 draws/s composite churn traced to two places:
puts raced in bursts because the bound-wait throttle either slept
the decode thread (starving the audio it waited for, underruns past
100; a covered wait once slept ~10 s realtime toward a far-ahead
frame) or escaped into early puts that evicted queued frames; and
every present returned the inner wgpu renderer's `Skipped` outcome,
which asks zgui for an immediate retry frame — doubling draw and
composite work on the shared iGPU. Admission deferral (below), a
timed flush, and returning `Presented` on chain success brought
presented to parity; the lane-open supply freeze (producer pause
closing its registration, scheduler parking and clearing its
window, ~15–20 s gaps with underruns in the hundreds) is fixed by
the pause drain-drop in `notes/riffle.md`.
What it took, beyond the path
above:

- The VA-API surface pool must be pre-sized (64 surfaces, `sw_format` set —
  current FFmpeg's frames init rejects the context without it). At the
  default pool the decoder stalls on surface exhaustion, coupling decode
  rate to the present rate (~4 fps of puts with the decode thread blocked
  in the driver, not computing).
- The client's read future must never be dropped mid-flight (split
  reader/writer halves, pinned read): cancelling a submitted socket read
  loses the bytes the kernel already copied and desyncs the frame stream
  (measured: garbage 1.24 GB length after ~85 s of media traffic).
- The TS audio config's `timescale` must be the TS clock (90 kHz), not the
  AAC sample rate the parser reports — the parser's value inflated the
  audio clock by 90000/sample_rate and every video frame read as late.
- Producer replay dedup keys on (segment, per-track index), not scalar-max
  pts: video pts are non-monotonic in decode order, so a pts frontier
  falsely skips B-frames behind a P-frame.
- The media sender's held frame needs a retry flag, not just a wake: the
  park latch watches the queues, and a held item is in neither (see
  `notes/riffle.md`). Without it the pipe lane wedges at the first full
  out buffer.
- The audio output stream starts on the first produced samples (and
  pauses across a seek) instead of at thread start: an empty ring waiting
  on the lane open counted as underruns, dozens before the first packet.
- Decoded frames queue pending and flush to the slot as the audio clock
  reaches them: putting frames as decoded presents each producer batch
  seconds early, then freezes — measured as slot pts frozen for seconds,
  then jumping ~10 s. The throttle is now at packet admission, not a
  sleep: past `DEFER_BOUND` (16) held frames the loop defers compressed
  video packets (no surfaces pinned) and decodes audio first — FIFO on
  one thread starved the ring whenever a burst arrived video-first —
  draining deferred packets FIFO before the inbox below the bound
  (once any packet is held, all later video queues behind it: decoding
  a later packet first loses its references, measured as h264 POC
  errors). Flush puts every clock-due frame, with a 4 ms timed flush
  when the inbox is empty: packet-arrival pacing alone caps puts at
  the audio packet rate (~47/s), and the backlog then ages into late
  drops (measured: late storm past 1000 after the open freeze).
  Sleeping the decode thread to pace puts was tried and rejected: it
  stalls the audio decoding the clock runs on.
- The feed into the decoder queues and drains with backpressure instead
  of dropping on a full channel (and the client's media queue awaits
  space instead of `try_send`): the lane-open burst overflowed both and
  dropped ~560 packets / ~118k audio samples that now arrive whole. The
  ring is sized for the daemon's full buffer-ahead (16 s), not 2 s.
- The watch tick runs at display cadence (16 ms) while watching: without
  it the damage-driven UI draws only on incidental events and held
  frames never map new video (~4 presented frames/s at the 250 ms tick).
  An animation-frame registration chain was tried and removed — it
  engaged the present pacer's hold and lowered presented rate.
  `present()` must also return `Presented` when the libplacebo chain
  succeeds: passing the inner wgpu renderer's `Skipped` outcome through
  asks zgui for an immediate retry frame, doubling draws (~123/s on a
  16 ms tick) and GPU composite work on the shared iGPU.
- The slot is a bounded queue (40) the renderer pops one frame per
  draw, not one-deep latest-wins: bursts absorbed there instead of
  overwriting unseen frames between draws (presented ≈ puts at 60/s
  sustained once queued; see the measured paragraph above).
- Raw decode capacity of this iGPU (ffmpeg VA-API, looping 1080p60 file):
  aggregate throughput saturates at ~350 fps — 1 stream 171 fps, 2×~127,
  3×~96, 4×~80, 6×~57 (borderline), 9×~38. Four 1080p60 streams are
  comfortable; nine (540 fps) are not possible on this hardware.

- Audio clock counts interleaved samples, not mono frames: the ring counters are
  in f32 values, so stereo playback needs `consumed / channels`. Treating them as
  frames made the audio clock run at 2× wall time — video raced through pending
  frames at ~90 fps then starved for 0.5 s at segment cadence (measured on
  denny/1jdab1; fixed with a stereo-clock unit test). The clock now also queues
  speed-tagged anchors per stretched chunk.
- Zero-buffer live join: the UI sends `buffer_ms: 0` (forward on arrival, no
  producer pause), the scheduler's first reload sends only the newest playlist
  segment to a non-backlog live lane, and the fresh lane anchors there. Measured
  on real denny and 1jdab1: live latency dropped from ~29–30 s (whole 15-segment
  window replay) to 2.6–3.7 s (then ~1.5–2 s under Catch-up), 60 puts/s =
  60 presented/s, 0 put/frame gaps, 0 late/resyncs/drops; 4×mock 1080p30 wall
  locked 30 puts/s = 30 presented/s with 0 put gaps and one startup frame gap.

### Wall mixer and sync groups (2026-12-15)

Each wall strip now has Mute, Solo, a gain fader and a pan fader, and audio is
routed independently of the focused anchor. Mute is applied in the output
callback by ramping the target gain to zero while still popping the ring: the
audio clock, video pacer and sync tap keep running, so mute/unmute does not
seek or drop frames and a mixer-muted stream still participates in group
listening (which taps pre-fader samples).

Measured on two real 60 fps streams (`ThePrimeagen`, `Wirtual`; the other two
configured channels were offline at test time): both held 60 puts/s = 60
presented/s across mute, multi-solo, mute-wins-over-solo and unmute routing
changes, with 0 late frames, 0 sample drops and audio underruns flat at their
startup values (19 and 54). The routing log matched the expected transition
sequence, and fader clicks reached the callbacks (`gain 0.15`, `pan 0.10`).
Syncing those unrelated streams took one 5.25 s listening pass and reported
`Could not sync: no shared audio between ThePrimeagen and Wirtual.` rather
than applying a bogus offset (group status `Not synced`).

Measured on the four-channel 30 fps mock wall (`mocka`–`mockd`, `SPEED=1`):
all four held 30 puts/s = 30 presented/s, 0 late, 0 sample drops, underruns
flat at their startup values (6, 14, 5, 7) through two sync passes. Grouping
`mocka + mockb` measured `mockb` late by 1307 ms and delayed it that much
(`Group synced. mockb delayed by 1.31 s.`); unsync then resync measured the
residual at 27 ms and delayed `mockb` by 0.03 s, confirming the first pass
aligned them. During the 1.31 s output delay the stream paused transport
(no frames put for the delay interval, then resumed at the same rate) with 0
late/dropped frames and 0 sample drops.

## Open

- Whether ANV accepts iHD's NV12 modifier on ADL-N. One frame answers it; if not,
  the fallback is a VA-API surface copy into a linear export, which is still one
  copy fewer than a host round trip.
- 10-bit: HEVC Main10/P010 for HDR, and whether the container metadata path
  carries over unchanged.
- Whether the player wants `AV_HWFRAME_MAP_DIRECT` only, or also a read mapping
  for the CPU-side color probing that `player.rs` does today.
