# Riffle: the daemon↔UI protocol

Status: Part I is designed and the **media lane is built** — the per-connection
state machine behind `StreamOpen`/`StreamUpdate`/`StreamClose`/`StreamSeek`, the
playhead estimate, the `LaneView` rows, and the path that actually pushes media:
one producer task per lane demuxes the pipeline's segments, packs access units
into objects and hands them to one datagram sender per connection, which drains
audio and edge-lane traffic first. The UI's receive half reassembles those
datagrams into whole access units and counts what it loses. Seek and an absolute
join are GOP-aligned from the retained window (a live open starts at the next
published segment). What is *not* built yet: the best-effort live join that
starts a GOP back and runs above 1× (the daemon does not pace above 1×), the UI's
decoder and player, and the zero-copy pipe path. RTSP
is gone — `play`, the RTSP listener and the RTP packetizers were removed — so the
only viewer path is this one. Parts II and III are implemented, and so is the
**QUIC carrier for the control plane**: self-signed certificates on both sides, a
pin per key, mutual authentication against `peers.json` and the typed-code
pairing that fills it. The ALPN is `riffle/1`.
It is one protocol: the RPC is the control plane (`Class::Control`) and media is
the same framing with media classes, over a carrier that can lose datagrams.

Part I is the transport and the media model. Part II is the control plane the
daemon and UI already speak. Part III is the UI's presentation path.

## Why RTSP goes

RTSP/RTP is built for a client across a network. It costs SDP negotiation, a
session state machine, RTP 90 kHz timestamps mapped to NTP, RTCP sender reports
once a second, `Range` signaling for the live position, TCP interleaving, and a
jitter/reorder buffer on the far side. The UI wants one thing: the next access
unit, or an older one when it is behind.

The daemon already holds exactly that. `rtsp/h264.rs` splits Annex-B NALs and
knows keyframes; `rtsp/ts.rs` demuxes and splits at AUD boundaries (PES is *not*
an AU boundary — `notes/ts-demux.md`). RTSP then shatters each AU into
STAP-A/FU-A datagrams under a 1450-byte budget and the UI puts them back
together. That round trip exists only to satisfy RTSP.

## Two carriers, one transport

| carrier | when | what it gives |
|---|---|---|
| pipe / domain socket | same machine | reliable ordered bytes, no loss, no reorder |
| QUIC over UDP | any other machine | streams + DATAGRAM, ACKs, pacing, congestion control, PMTU |

`compio-quic` 0.8.x (quinn-proto 0.11 + rustls 0.23) on the compio reactor,
pinned. The pipe is not the second-class path — it is the fast one, and the only
one that can hand over arena slots.

The datagram channel is what media rides on over QUIC: `quic::Datagrams`
(`session.datagrams()`) sends, receives and reports the payload budget, and both
endpoints advertise DATAGRAM in their `TransportConfig`
(`max_datagram_frame_size` derived from a 256 KiB receive buffer, so 65535 on the
wire). `max_size()` is quinn's per-path budget — the peer's parameter and the
current MTU, minus the DATAGRAM frame header and the QUIC/IP overhead — 1162
bytes on loopback after a default handshake. **The packer is driven by that
number, never by a constant**: `media::wire::Packer` is built from it and
re-reads it per segment, because it moves with PMTU discovery, and the
loopback figure is below the 1200-byte reference `DATAGRAM_BUDGET` (a fragment
sized from 1200 is refused by the carrier as `TooLarge`). `send` copies the
payload because quinn frees it only after transmission; `TooLarge` carries the
size and the budget, `Unsupported` means the peer never advertised DATAGRAM,
`Closed` means the connection is gone. A QUIC `Client` keeps the same handle
(`Client::datagrams()`), so the control stream and the media lane share one
connection.

**The pipe carries media on the same connection as the control plane.** Both
carriers use one frame — `u32` payload length, a one-byte class, then the
payload (`riffle::codec`) — where class 0 is a `postcard` control message and
class 1 is one object in the datagram form. The frame prefix changed without a
`PROTOCOL_VERSION` bump: it is framing, not a message, and both ends are one
build. On the pipe the daemon's media sender appends class-1 frames to the
connection's own out buffer, the one `Conn::push` writes control frames into, so
one writer carries both and there is no second ordering to keep. Media stops at
half of `MAX_OUT`, so a lane can never be why a connection overflows and loses
its control frames; the sender asks the loop to write through `PipeSignal`
rather than waiting for the next tick, and `MediaSender::resume` lets it refill
once the loop has swapped the buffer into a write. `resume` sets a retry flag
as well as waking: a frame the carrier had no room for is held outside the
queues, invisible to the sender task's park latch, so a bare wake re-parks it
forever — measured as a lane wedged after the first full out buffer (frames
frozen while the scheduler dropped segments for a lagging consumer).

The datagram path is still the only one for a remote client, and `NoMediaCarrier`
is now only the QUIC peer that never advertised DATAGRAM. The zero-copy pipe
path — a frame naming an arena slot instead of a byte range — is still a later
task; today's pipe frame is a copy, and a local one.

## The media lane

Two tasks per connection, and the split is what makes priority decidable in one
place:

- **a lane producer** per attached lane (`media::lane::LaneProducer`) registers
  as a spool consumer, reads each published segment into a reusable buffer,
  demuxes it with `SegmentSource` (TS or fMP4, detected from the bytes; fMP4
  uses the `EXT-X-MAP` init segment the scheduler delivers as
  `SegmentMessage::Init`), packs each access unit with a `Packer` and offers the
  fragments to the sender. One demuxer and one packer per lane, so the MPEG-TS
  PMT, the fMP4 running decode time and the object ids are per lane.
- **one media sender** per connection (`media::lane::MediaSender`) owns the
  carrier — the `Datagrams` handle over QUIC, the connection's out buffer on the
  pipe — and two bounded queues. Everything that sends media goes through it, so
  the ordering is in one place: `high` (audio, and video from a lane at the edge)
  is drained completely before `low` (video from a lane that is catching up). A
  caught-up burst fills a queue, and the producer waits for room rather than
  dropping: a fragment of a keyframe is not cheaper than the whole access unit,
  it is a broken picture. On the pipe the sender writes class-1 frames straight
  into `Conn::out` until media holds half of `MAX_OUT`, then holds the frame and
  waits — so control frames are never behind a picture, and nothing is dropped.
  `PipeSignal` wakes the loop, which is the only writer, to arm the write.

`StreamOpen` over either carrier attaches the pipeline, spawns the producer and
starts the sender lazily; `StreamClose`, a closed connection and
`Registry::detach` stop both. A producer stops when its segment channel closes, which is the same signal
the scheduler sees: a closed consumer, never a full one.

Only elementary stream crosses either carrier. No MPEG-TS, no fMP4: containers
exist on disk and inside the fetch path only. The demuxer is incremental and
emits an access unit as soon as the AU is complete, never waiting for a whole
segment. The AU is the atomic unit; within one, the transport fragments at
~1200 bytes.

## Connection, lane, object

- **connection** — one per UI. Control and media share it; QUIC multiplexing
  removes the head-of-line blocking that argued for a second one.
- **lane** — one per watched stream, unlimited. A lane is a reader position and a
  rate, not a queue.
- **object** — one access unit, one audio frame, one blob. The unit the policy
  bits apply to.

### One header

Datagram: 20 B, ~1.7% of a 1200-byte payload.

```
u8 class | u16 lane | u8 flags | u64 obj_id | u32 total_len | u32 frag_offset | payload
```

A pipe or control-stream frame is `u32 payload_len | u8 frame_class | payload`:
five bytes of framing, then the same object bytes as a datagram's payload
(frame class 1) or a `postcard` message (class 0). So an object on the pipe is
25 B of framing rather than 20. `lane` is
what a QUIC DATAGRAM frame has none of: the frame carries no stream association,
so the header names the lane. Control objects use lane 0, and a media lane's
number is the same one its `obj_id` range is seeded from. `obj_id` is monotonic
per lane for the life of the connection and **never reset**, so a seek needs no
epoch field and "drop if `obj_id <= last_delivered`" survives one. `flags` is
`supersede | keyframe | last_fragment`.

The header carries no timestamp, so a media object's payload opens with one:
`pts` then `dts`, two big-endian `i64`s in the track's own timescale (the one
`StreamConfig` carries — 90 kHz for MPEG-TS, the `mdhd` timescale for fMP4).
The 16 bytes count toward `total_len` and fragment like any other payload
byte, so they arrive with the access unit they time and no extra field is paid
for by control messages and blobs.

### Policy, not delivery classes

Reliability and ordering are per object, not per connection.

| class | retransmit incomplete | cross-object | note |
|---|---|---|---|
| video AU | no | supersede | datamosh on loss |
| audio frame | no — sent twice | supersede | absolute priority in the lane |
| control, acks | yes | ordered | bidi stream 0 |
| blob | yes | independent | one unidirectional stream per object |
| state update | no | supersede | versioned, coalesced |

That is the whole taxonomy. Neither "reliable unordered" nor "unreliable ordered"
needs to exist as a delivery class: order *inside* an object is free, and order
*between* objects is the `supersede` bit.

## Push, not pull

The daemon pushes; a UI cannot ask for what has not been sent. It reports where
it is:

```
StreamPlayback { position, rate, buffer_ms }    // on change, plus a 5 s heartbeat
```

The daemon keeps one estimate — reported position advanced by rate and elapsed
time — and pushes while

```
sent_position < predicted_playhead + buffer_ms
```

and never faster than data exists. That single rule produces all three
behaviors:

- **at the edge** — "data exists" is the binding constraint, so AUs leave as the
  demuxer emits them. Chunk by chunk, no lookahead, no added latency.
- **below 1×** — the playhead falls behind, `sent_position` runs ahead until the
  buffer is full, and the daemon stops reading until it catches up.
- **a DVR seek** — it fills `buffer_ms` forward from the seek point.

`buffer_ms` clamps to 0–120 s, and is **the client's RAM**: the daemon retains
nothing per lane. The UI sends 0 — forward on arrival, the local-socket
`cache-pause=no` path. With 0 the push rule is disabled (`may_send` always true)
and the producer never pauses; the client's audio clock paces playback at 1× and
the daemon simply turns fetched segments into access units as they arrive. The
5 s heartbeat still reports the consumed position for lane state and supersede,
and exists for clock drift between the two estimates, not for liveness — a stall
at the edge is already known to the daemon, because it has nothing more to send.

There is no credit protocol and no window on the wire. This rule *is* the flow
control, which is also why "unlimited lanes" is cheap on the daemon side.

### How it is enforced

`sent_position` is per lane and per track, in broadcast milliseconds: the media
timestamp of the last access unit handed to the carrier, with the container's
clock mapped onto the playlist's by a per-track offset taken from the first
access unit seen. The producer checks the rule before every access unit, and when
it fails there is no queue to fill: the rest of the segment is dropped and the
lane pauses **without** tearing its registration down — incoming segment
messages are drained and dropped while paused (Init/discontinuity still
apply), so the scheduler never sees an empty reader set mid-pause. (Closing
the registration instead let the scheduler park and clear its window on
every pause, and each resume restarted from the edge with a pts gap and
seconds of fetch latency: measured ~15–20 s supply freezes at lane open.)
It waits on a computed deadline (capped at 500 ms, so a `StreamUpdate` is
noticed), then re-registers with the retained window — the new
registration is adopted before the old one closes, for the same reason —
because a lane that was paused is behind by construction. Access units it
already sent are recognized and skipped, so the replay neither duplicates
nor counts as loss.

That is why `LaneState::Paused` is real now: it is a lane whose producer has
pushed the whole buffer and is waiting, which is exactly `buffered_ahead_ms >=
buffer_ms`. `Starved` still outranks it.

## Video: unreliable ordered, and it never gives up

Drops are whole AUs. A truncated AU is not a broken picture, it is a broken
bitstream — CABAC desync, garbage, or a hard error.

On loss the UI keeps decoding against a stale reference and lets the picture
smear: it does not freeze and does not flush. Concretely, `AV_EF_EXPLODE` off,
`FF_EC_GUESS_MVS | FF_EC_DEBLOCK` on, and **no** `avcodec_flush_buffers`. At
Twitch's ~2 s GOP a smear heals itself within a GOP, and live Twitch has no
keyframe-request API anyway, so gating on the next IDR buys a freeze and nothing
else.

There is no drift threshold. The picture may look wrong for a while after a bad
patch and recovers at the next IDR.

Keyframes are one `keyframe` bit — the same fact `AV_PKT_FLAG_KEY` carries, set on
any IRAP including HEVC CRA. The UI drops RASL pictures itself when it starts at a
CRA; the transport does not model IDR vs CRA vs BLA.

### The supersede drop, as built

An access unit more than a moment behind the playhead is skipped whole and
counted: `dropped_video` in `LaneView`, summed per lane into `ConnStats`, and
`recovering` is true while a video drop is inside the last 4 s. The margin is one
second — an AU that just went by is the one the client is about to present, so
dropping it would stutter far more often than it saves a byte, and one second of
slack covers a report interval and a segment's jitter. Nothing else is trimmed:
an object is shipped or not shipped. A `Live` report anchors the estimate one
`buffer_ms` behind the live edge (the client consumes from the tail of its
buffer, not at the edge), and never moves it backward: the window's edge can
lag what the producer already sent, and re-anchoring to it directly would jump
the playhead past unsent access units — measured at 540 video AUs dropped at
the first heartbeat before this fix. The estimate is also seeded from the
producer's own sent frontier (one buffer behind it) before that max, so a
lagging window edge cannot balloon `ahead` and pause the producer for the
whole lag (measured at 20–25 s on the mock; bounded by one buffer after). Datagram send failures are counted too, on
`ConnStats::lost`, because a carrier that refuses a datagram is the local half of
"lost" and has to be visible beside the network's half.

### The receive half, as built

The UI's `MediaReceiver` takes one object in its datagram form from whichever
carrier the connection has — a QUIC DATAGRAM frame, or the payload of a class-1
frame on the pipe (`media::Source`) — and demultiplexes by `(lane, class)`,
reassembling each object by `obj_id` and `frag_offset`, so fragments may arrive
out of order and two objects or two lanes may interleave. An object is never
delivered partial:
if a fragment is missing when a newer `obj_id` on the lane completes, or the
500 ms deadline passes, the whole object is dropped and counted by class. An
`obj_id` at or below its class's high-water mark is discarded, which is also what
makes the duplicated audio object arrive once. The mark is per class, not per
lane: object ids are lane-global but completion order across classes is not
(the sender drains audio ahead of low-priority, behind-edge video), so a
per-lane mark would silently doom in-flight video objects whenever an audio
object completed first. Delivered and dropped counts and
the last unit's lane/`pts` live in the UI; they are not the daemon's numbers,
and `ConnStats` stays the send side. Completed units queue in the sink and
the receiver task awaits feed space before reading more, so a decoder-side
backlog backpressures the carrier instead of dropping whole units (the
drop-on-full behaviour it replaced lost ~560 packets to the lane-open
burst; the queue is bounded in practice by the daemon's buffer-ahead cap).

## Audio

Separate class, same lane, never sharing video's fate. ~400 B per AAC frame, so it
is **sent twice** rather than retransmitted: +16 KB/s buys near-zero loss without
a round trip, and a round trip is the only thing that could make it late.

Audio has absolute priority inside the lane: when the congestion window cannot
carry both, a video AU is dropped. Audio also drives the playback clock; video is
presented to match it.

Both halves are built: the producer offers every audio fragment twice into the
high queue, and the sender drains high before low.

### Tempo catch-up (WSOLA)

The Watch controls carry a **Catch up** toggle for the anchor player. Audio runs
through a real-time WSOLA stretcher (adapted from `syncprobe/src/analyze.rs`,
the scirc/mpv `scaletempo2` family: 8 ms synthesis hop, 16 ms Hann window with
50% overlap, similarity search of the new frame's overlap against the previous
frame's continuation, overlap-add normalised by window weight). The search radius
is bounded by the tempo deviation itself so it cannot snap to the previous
frame's exact continuation and silently play at 1×. At unity speed the
overlap-add reproduces the input; above 1× it consumes source faster without
shifting pitch.

The ring can hold chunks stretched at different speeds during a catch-up, so
the clock queues one anchor per pushed chunk (`out_pos`, media `pts`, timescale,
sample rate, channels, speed) and picks the anchor covering the consumed sample
position. The video clock schema uses the same speed for video-only/muted
playback. While speeding up, video frames are kept near the audio clock (stale
pending frames dropped and slot frames trimmed) so the display does not build a
backlog it would have to play through at 1× afterwards.

The speed controller adapts the MPV prototype (`mpv.ts`): a 1 s moving average
of remaining time-to-live-edge steered by `exp(0.17 * error)` with 0.9–2.0×
clamp, 200 ms decision interval, 0.03 s outer / 0.015 s inner hysteresis
deadzones, and 0.01 step deadband. Two adaptations for this daemon: the edge is
the daemon's reported segment edge with no wall-clock extrapolation between
updates (extrapolating overstates available media and drains the ring), and the
target is 1.5 s rather than 0.5 s because HLS lists ~1.5–2 s segments in steps
and a 0.5 s target runs past the newest segment and waits for the next listing
(measured: 22 put/frame gaps and underruns climbing to 173 at 0.5 s; 0 gaps,
underruns unchanged, 60 fps at 1.5 s).

### Wall mixer and sync groups

Every wall stream is its own mixer strip. Audibility is routed per channel:
`audible = !muted && (no member is soloed || this member is soloed)`; all
members default unmuted, mute wins over solo, and any number of members may be
soloed. The anchor is only the focused tile (seek, status, chat, catch-up), not
the audio owner. Each player still owns one cpal output stream; its callback
reads the strip's atomic routing, gain and pan and applies them with a
per-buffer ramp so a fader or mute move does not click. Gain is linear (0–4
internally, 0–1.5 on the strip fader, unity 1.0); pan is stereo balance (−1
left .. 1 right) that attenuates the opposite channel. Routing is applied in
the callback, not by stopping the transport: a muted player still pops the
ring and advances its audio clock and video pacer, with its effective target
gain ramped to zero, so muting drops no frames and unmute resumes at the live
point with no seek/resync. The `Wall` stores mute/solo/gain/pan per channel in
`LocalStorage`, and `Player::set_gain`/`set_pan` dedupe against the last coarse
value so the UI tick does not spam the bounded command channel.

A sync group is a set of wall streams that carry shared audio (co-streams,
watch-party feeds) and should play that audio together. **Sync** starts one
listening pass at a time:

1. Each member's output tap asks its audio callback to record a 5 s mono
   downmix decimated to ~8 kHz. The tap is taken from the samples actually
   handed to the device, before the strip's gain/pan, and reserves its capture
   buffer up front so the real-time callback never allocates.
2. After 5.25 s the UI correlates each member's capture against the first
   member. A box-decimated (`/8`) normalized waveform correlation finds the
   coarse lag over ±2 s; a full-rate normalized waveform correlation over the
   central window refines it to one sample. A peak below 0.15 is rejected as
   unrelated audio instead of applying a bogus offset. Captures shorter than
   the full 5 s (for example an underrun during the pass) shrink the search
   range while keeping at least 0.5 s of central waveform. Lag uses the
   syncprobe convention: positive means `other[n + d] == reference[n]`, so
   `other` is late.
3. The group's latest stream is the anchor (largest lag); every earlier member
   gets an output delay of `latest - lag`. The callback emits silence until a
   shared deadline without popping the ring, which freezes that player's audio
   clock and therefore its video pacer; the early stream resumes where it left
   off, aligned with the latest one. The UI records each member's applied
   delay in `shifts_ms` and reports it in the strip status.

The pass reports missing players, silent/no-audio captures, and unrelated
streams explicitly instead of claiming success. Unsync, group delete, member
removal, player close/stop and stream end clear the members' delays and reset
the group to Not synced; a sequence counter cancels a pass whose wall or
members changed while listening. Alignment is integer-millisecond and only
delays early streams (it does not trim late ones or stretch tempo), so synced
streams trade some live latency for a common playback point. Because the tap
records pre-fader samples, a mixer-muted member still has a running audio
callback and participates in listening normally.

## Seek, join and the window

- **Seek** is GOP-aligned by the daemon and precise by the client. `StreamSeek {
  target }` → `StreamStarted { start_pts, start_segment }`; the client discards
  decoded frames before its target. Trimming in the daemon would remove the
  keyframe needed to decode the target, so it is not merely expensive — it is
  wrong.
- **Joining live** starts at the *previous* IDR from the window, runs above 1×
  until it reaches the edge, then settles to 1×. Join is instant; the cost is
  being one GOP behind, which is invisible on a live stream.
- **A position outside the retained window** is clamped forward to the oldest
  retained segment and reported through `StreamStarted`, so the client knows it
  jumped. This is a rare path: a DVR 403, or a DVR URL that cannot be resolved.

As built:

- The window a seek reads is the pipeline's live window (the scheduler's
  `Segments` snapshot). The DVR archive's front is **not** in it — the media lane
  has no DVR reader — so a target in the archived past is clamped to the live
  window's oldest segment and reported `trimmed`, not served.
- `registry::seek_point` copies the window out (a `RefCell` borrow never crosses
  an await), reads one segment's spool and demuxes it with `SegmentSource`, then
  asks `SegmentSource::seek_keyframe` for the last video keyframe at or before
  the target — or the segment's first when the target precedes them all. Twitch's
  fMP4 segments carry several IRAPs, so a segment boundary is not a GOP boundary
  and the answer must come from the access units.
- Only a **closed** spool is demuxed. The newest window segment is usually still
  arriving, and reading it would wait inside a request handler; the last keyframe
  before it is a GOP-aligned start the client's discard covers.
- The reply's `start_pts_ms` is the keyframe on the broadcast timeline (the same
  anchor rule the producer uses, so the first unit it sends agrees exactly) and
  `start_sequence` is that segment's playlist sequence. The lane's estimate moves
  to the keyframe and its producer is stopped and restarted through
  `Conn::start_lane`, which reuses the lane's object-id range. The new producer
  registers with `backlog`, skips whole segments before the one it was given, and
  drops access units before the keyframe: the first unit the client receives is
  the one the reply named. A start whose segment rotated out of the window
  degrades to the first replayed segment after it.
- Opening a lane at `PlaybackPosition::Live` starts at the newest segment of the
  playlist window, not at its oldest: a fresh scheduler's first reload marks the
  newest media item and skips the older window for non-backlog (live) consumers,
  while backlog (recording) consumers still receive the retained tail. The
  producer anchors at the first access unit of that newest segment, and the
  fresh pipeline therefore joins at the live edge with no 30 s window replay.
  Opening at an absolute position is treated as a seek with no reply and is
  GOP-aligned the same way.

## Codecs

- v1: H.264 over MPEG-TS.
- Then: H.265, which Twitch carries **only in fMP4**, so it needs an fMP4 demuxer
  (`moof`/`trun`/`mdat`, init-segment `hvcC`, length-prefixed NALs converted to
  Annex-B). That is a deliverable of its own and is not allowed to block the
  transport. The same path later carries AV1.
- Codec config is one opaque blob — the raw `avcC` / `hvcC` / `av1C` record —
  which is bit-for-bit what `avcodec_open2` takes as `extradata`. No per-codec
  parameter-set modeling.

`StreamConfig { video: { codec, extradata, timescale, width, height }, audio: {
extradata, timescale, sample_rate, channels } }`, sent once, reliably, before any
object.

## Multiple lanes

Unlimited, bounded by the network, the client's decoder, and the arena. Two
streamers in the same room means two lanes with independent playheads, and the
client's playback modulator nudges each with small rate corrections (0.98–1.02) —
which is why a rate change must never cause a burst or a gap.

Edge lanes get strict priority over catching-up lanes. A catch-up has no deadline;
a live lane does. As built, that is one bit at offer time — `Priority::of(class,
at_edge)`, where `at_edge` is "within 2 s of the newest published segment" — and
two queues in the connection's sender, drained high first. It is not a scheduler
and it is not preemptive: an access unit already handed to quinn cannot be
reordered, which is enough because the only thing that matters is that audio and
the live lane never queue behind a catch-up burst.

`StreamKey` becomes `{ channel, stream_id, quality }`. The stream id (Twitch's
`BROADCAST-ID`) is the identity, so a restream is a different stream and an old
lane never inherits a new broadcast. The channel rides along for attribution,
because a lane whose broadcast just ended must still be able to name its channel.

Object ids are unique per connection: each lane's packer starts at a disjoint
range (`lane << 40`), so two lanes can never emit the same `obj_id`. The header
also carries the lane itself, so a client watching two lanes on one connection
demultiplexes by `(lane, class)` and never has to infer the lane from the id
range — a received object names its lane directly.

## Blobs and avatars

`ChannelView` carries `avatar` where the id is a content hash, not a path.
`GetAvatar { id }` on the control plane returns the bytes; the UI caches them by
hash in its own directory and hands ZGUI a local file, because ZGUI's image
element reads files and not URLs. There is no size hint yet: the daemon has no
image encoder, so it serves the picture as Twitch did and the client scales it
where it draws. A blob is an object with `retransmit + independent`, and nothing
else.

## Zero copy ends at the pipe

The spool is a chain of 192 KiB arena slots with cursor readers. On the same
machine a message can carry a slot range instead of bytes, so the media path
copies nothing. That is what the pipe is for, and it is why the local path is not
"QUIC over loopback".

QUIC copies by construction — it encrypts — so the handle path is a carrier
property, not a protocol assumption.

## Trust: pinned keys, typed code

TLS 1.3, a self-signed certificate on each side, no CA. The pin is the SPKI's
SHA-256, i.e. the key rather than the certificate wrapper, so a renewal is not a
false alarm.

Pairing, once per client:

1. `siphon-daemon pair` opens a 120 s window: one attempt at a time, no RPC
   served.
2. The UI connects, and both sides derive a short authentication string from the
   TLS exporter, which is bound to the full transcript including both
   certificates. An active MITM produces two different strings.
3. The daemon prints its string; the user types it into the UI; the UI sends it
   back over the provisional connection.
4. Match: the daemon pins the client's SPKI in `peers.json` and the UI pins the
   daemon's. Mismatch: everything is torn down and forgotten.

The typed code is proof, not comparison — an MITM on the UI's leg cannot produce
the daemon's string. Revocation is deleting an entry from `peers.json`, which the
daemon's refresh applies within a second: the operator of a remote daemon is
someone who edits JSON.

No session resumption and no 0-RTT. Resumption skips certificate verification, so
it would bypass the pin on exactly the reconnects it exists to speed up, and 0-RTT
early data is replayable. What a roamed UI needs is QUIC connection migration,
which needs neither.

Keys are 0600 on Unix and DPAPI on Windows, and are never regenerated by an
update: a new daemon key is an explicit re-pair for every client.

## Reaching the daemon

`network.listen: Vec<String>` in `config.json`, already in the schema and already
migrated. Empty means no UDP listener at all, and a local install uses the pipe.
Non-empty binds those `host:port`s, and **remote clients get full capability** —
`ApplyUpdate` and `SetRecordDir` included, because the operator of a remote daemon
is the same person. `network.remoteControl` and `RemoteCapability` are deleted;
the gate is `listen.is_empty()`.

The pipe stays bound regardless. `ui.json`'s `Connection::Remote { endpoint,
fingerprint, label }` and `active_connection` are what the UI worker resolves its
target from: `Target::of(settings.active(), APP_ID)` is the pipe for `Local` and
`Client::connect_quic(endpoint, fingerprint, identity)` for `Remote`, read once
at startup and replaced when a pairing succeeds — the settings file is not
polled, the pairing event is the only thing that moves it. The window remains
local-start-only: `service::ensure_running` still spawns a local daemon, and
there is no switch back to `Local` from the interface yet.

## Telemetry

`ConnHealth` gains `rtt_ms`, `cwnd_bytes`, `lost`, `dropped_video`, `dropped_audio`,
`last_drop_age_ms`, and a derived `recovering`. Datamosh makes drops normal, so
they have to be visible, or "smearing because lossy" is indistinguishable from
"smearing because broken".

`Update::Lane(LaneView)` and `Update::LaneRemove(StreamKey)`, coalesced per key:

```
LaneView { key, state, position_ms, playhead_ms, buffered_ahead_ms, rate,
           dropped_video, dropped_audio, recovering, started_ms }
```

The snapshot carries `lanes: Vec<LaneView>` for this connection's lanes only.

## What stays

`play` keeps its RTSP server: it is the external harness (`ffplay`, `ffprobe`) and
the only way to check the packetizers against a real client. Removing the UI's use
of RTSP does not delete `crates/daemon/src/rtsp/`; the packetizers just stop being
on the critical path.

## Open

- **AV1** — the same fMP4 path, a different config record and OBU framing.
- **Quality downgrade under pressure** — audio-only today, a different video track
  later.
- **Cross-lane alignment** — the client's modulator owns it and is audio-driven; a
  manual offset knob first. The protocol carries no anchor for it.
- **Frame-accurate seek** — the daemon is GOP-accurate; going finer needs an AU
  index in the demuxer.
- **DVR 403** — the one path that turns a clamp into a restart.

## Rejected

- **TQUIC** — a better `!Send` shape than quinn, but DATAGRAM exists only on an
  unmerged branch, there is no custom certificate verifier and no way to require a
  client certificate, no TLS exporter, the peer certificate is unreachable from a
  connection, TLS config takes file paths only, and a git dependency cannot build
  because BoringSSL is a submodule. It is an HTTP/3 client, not a transport.
- **quiche** — sans-IO, and the only option with RFC 7250 raw public keys, i.e.
  literally "present a key, no certificate". Killed by BoringSSL in a hermetic
  Nix cross-build to MSVC.
- **A hand-rolled protocol over UDP** — that is a congestion controller, ACK
  ranges, RTT estimation, flow control and PMTU discovery to own and debug, for a
  6–40 Mbps workload that every library serves at 6–13 Gbps.
- **Noise instead of TLS** — dropping TLS was the goal, not the mechanism. QUIC
  makes the handshake mandatory, and the SAS falls out of the exporter.
- **SRT / RIST** — reliable ordered only, which deletes latest-wins and datamosh.
- **A subchannel per channel for RPC ordering** — versions make order irrelevant;
  `Update` is already an idempotent entity value.
- **Four delivery classes** — two policy bits on an object cover every class.
- **Credit, or any window on the wire** — the playhead estimate is the flow
  control.
- **A daemon-side lookahead buffer** — the buffer is the client's RAM.
- **A datamosh drift threshold** — it recovers at the next IDR.

---

# Part II: the control plane

Status: implemented. `crates/shared` (`siphon-shared`) owns the typed protocol,
postcard framing and client in its `riffle` module, the per-client settings schema
in `settings`, and the JSON file layer in `store`; `crates/daemon` owns config,
GQL, Hermes, the daemon loop, the stream registry, telemetry and the admin RPC
server. The UI
is `crates/ui` (ZGUI, binary `siphon`) and talks only over the RPC. It presents
through a Vulkan WSI swapchain owned by libplacebo (SDR unless the client's HDR
setting asks otherwise), starts the daemon
when the admin port is idle and restarts it at the process level (PID file +
terminate), never through the socket: a frozen daemon must still be restartable
from the tray.

## Goal

The whole app is Siphon. The long-lived process is the **Siphon backend** (today
`daemon`); the tray/window is the **Siphon UI**. The backend owns all behavior
and the UI is a dumb renderer:

- backend: config load/save/migrate, GQL resolution, Hermes, live/title
  transitions, monitor list, pipelines, disk, telemetry;
- UI: render the latest state, send user intents, decide and show notifications,
  own the notification center and the tray. No GQL, no Hermes, no daemon-config
  writes.

The two talk over one typed RPC. The protocol types live in one crate so the
compiler catches drift; no field layout is duplicated between client and server.

```
Siphon UI (ZGUI)  ── typed RPC ──  Siphon backend (compio)
                                      ├─ app state (config, channels, transitions)
                                      ├─ GQL + Hermes
                                      ├─ channels (record flags) → pipelines
                                      └─ RTSP listener
```

`play` is gone: it existed only to serve RTSP. `record` and `daemon` remain.

## Transport

- A Windows named pipe (`\\.\pipe\siphon-<app id>`) or a Unix domain socket
  (`$XDG_RUNTIME_DIR/siphon-<app id>.sock`, 0600), separate from RTSP.
  `daemon --admin <endpoint>` overrides it; `--no-admin` disables it. RTSP
  `--bind` may be `0.0.0.0`; the admin surface cannot follow it, and OS access
  control is the process user's.
- No HTTP, WebSocket or gRPC: the client and server are both compio in this
  workspace, and the only missing part is an envelope. No auth beyond the
  pipe/socket permissions.
- Frame: `u32` big-endian payload length, then a one-byte class, then the
  payload — `postcard` for class 0, one object's datagram form for class 1
  (`PROTOCOL_VERSION` 6). Each class is capped (1 MiB for control,
  `object::MAX_OBJECT` for media) and rejected before the payload is read. The
  codec is one module, so the encoding can be swapped without touching the
  message types.
- First exchange is `Hello`/`Welcome`: magic, `PROTOCOL_VERSION`, app version.
  A mismatched version is rejected with a typed error, not a decode panic.

```text
ClientMessage::Hello { magic, protocol, app_version }
ServerMessage::Welcome { protocol, server_version }
ClientMessage::Request { id, request }
ServerMessage::Response { id, result: Result<Response, RpcError> }
ServerMessage::Update { revision, update }
```

## State model

The UI is fine-grained reactive (ZGUI), so the steady state is **entity-level
updates**, not whole snapshots and not per-field patches:

- On connect: `Welcome`, then one full `Snapshot`. The daemon's bus has an
  internal revision for coalescing; it is **not** on the wire, so there is no
  client-side gap detection.
- Then `Update`s. Each update carries a complete entity value (a channel row, a
  pipeline row, the config, the arena summary), so it is idempotent and can be
  coalesced by entity without losing correctness.
- On reconnect the Hello snapshot replaces every row. Mid-connection `GetSnapshot`
  is a real request with a registered waiter: a fire-and-forget send would have
  its `Response::Snapshot` discarded by the client's response demux. The UI uses
  it to repair dropped events; without a wire revision the overflow is the only
  signal that a resync is needed.
- The snapshot is the resync mechanism; it is not sent on every change. A full
  UI queue holds the worker's snapshot send rather than dropping it — a window
  in the tray draws no frames, so the old rows must not survive the reconnect.

```rust
struct Snapshot {
    config: Config,
    conn: ConnHealth,
    channels: Vec<ChannelView>,
    pending: Vec<String>,
    pipelines: Vec<PipelineView>,
    /// This connection's lanes only.
    lanes: Vec<LaneView>,
    arena: ArenaSummary,
    downloader: DownloaderSummary,
    logs: Vec<LogEntry>,
    error: Option<String>,
    update: Option<UpdateView>,
}

enum Update {
    Config(Config),
    Conn(ConnHealth),
    ChannelUpsert(Box<ChannelView>),
    ChannelRemove(u64),
    Pending(Vec<String>),
    PipelineUpsert(PipelineView),
    PipelineRemove(StreamKey),
    Segment { key: StreamKey, record: SegmentRecord },
    /// Per connection, written straight to its own queue, never broadcast.
    Lane(LaneView),
    LaneRemove(StreamKey),
    Arena(ArenaSummary),
    Downloader(DownloaderSummary),
    /// Append-only: never coalesced, because the transition is the value. The
    /// client decides whether it is worth a toast.
    StreamEvent(Box<StreamEvent>),
    Log(LogEntry),
    Error(Option<String>),
    Update(Option<UpdateView>),
}
```

`ChannelView` carries what the UI renders: id, login, display name, the resolved
switch color (`chatColor`, or a generated `oklch(...)` fallback), the avatar's
content id, live, title, game, the game id, viewers, stream start as
milliseconds, when it was last live
(`last_live_ms`), Twitch's `BROADCAST-ID`, the last per-channel failure
(`error`), and the per-channel `record` switch — the notification switches are
the client's and never cross this boundary. `last_live_ms` is Twitch's
`lastBroadcast.startedAt`, and the name is
a misnomer: while the channel is live it is roughly the broadcast's start,
which Twitch reports about five seconds after the real one, and while offline
it is when that broadcast *ended*. `stream_start_ms` (from `stream.createdAt`)
is the accurate start, so an uptime or a duration reads that and never
`last_live_ms`. `stream-down` writes the local end time first so the row never
shows the start of a stream that just ended, and the next baseline poll
overwrites it with Twitch's own end time; they differ by seconds, which the
UI's minute-granular relative text hides. That makes the field an ordering key:
newest live first for the live tier, most recently live first for the offline
tier — which is what puts a channel that has been dark for weeks at the bottom.
`error` is the channel's own resolve failure, cleared by the next successful
refresh; pipeline and disk failures stay on their own entities and the UI
merges them by login. ZGUI's image element reads files, not URLs, so
`avatar::ensure` downloads each picture once into the daemon's data directory
under the hash of its bytes and the row carries that id; the client fetches the
bytes with `GetAvatar` and caches them in its own directory, so a UI on another
machine is served too. The workspace version (`0.5.0`) is shared by `daemon`,
`siphon-shared` and `siphon-ui` because the Hello/Welcome carries it;
`libplacebo-sys` and the
`video` prototype keep their own `0.1.0`. `PipelineView` carries key, state (live/offline/stopped),
pinned, recording, sessions, position, live edge, segment tail, window size,
counters, last error and the attached recorder's `disk` counters. `SegmentRecord`
is only scalars; the segment ring is queryable and updates append to it.

Pins are the one ordering fact the daemon never sees: `ui.json`'s `channels`
map holds a `pinned` flag per channel id (`siphon_shared::settings`), and a
snapshot only decides which rows are drawn, not what is pinned — an entry for a
channel that is no longer followed is inert rather than pruned. Ordering
therefore differs per window, which is the point. There is no separate
`pins.json`.

`LogEntry` is the daemon's bounded event ring (`LOG_CAP`, 512): `seq`, `at_ms`,
level, subsystem target, message, and the stream identity beside it (`login`,
`stream_id`) so the Notifications tab's Logs section can correlate a line with the recording on disk. `Update::Log` is append-only and never coalesced. The ringlives on the bus, not the app, so the registry can log a recording start/stop
and the snapshot still carries the whole history.

Requests:

- intents: `AddLogin { login }`, `RemoveChannel`, `SetRecordDir(Option<String>)`,
  `SetRecordDualFormat(bool)`, `SetRecord { channel, record }`, `ClearError`,
  `ApplyUpdate`, `PipelineStop { key, force }`, `PipelineRestart(StreamKey)`,
  `DisconnectViewers(StreamKey)`, `RecordOnce { login, quality }`. The
  notification switches and the word filter are not here: they are client
  settings, written to the client's own `ui.json`;
- queries: `GetSnapshot`, `GetStreamDetail { key }`, `ListSegments { key,
  limit }`, `GetArena`, `GetDownloader`, `GetDisk { key }`, `GetAvatar { id }`.

An intent returns an ack or a typed `RpcError`; the resulting state change
arrives as an `Update`. The UI may optimistically render a toggle, but the
backend remains authoritative.

## Ordering and backpressure

- Connections are slots in the daemon loop, not tasks: each `riffle::Conn` owns its
  frame decoder and outbound `Vec<u8>`, and the loop arms one read op and one
  write op at a time. A request is handled inline with `&mut` access to the
  backend state, so the response is queued before the next loop pass. A snapshot
  is a plain function returning an owned value.
- The listener is a task that only accepts; it hands the raw stream to the loop
  through one kanal queue.
- The bus is one coalesced queue, not one per connection. The loop encodes each
  update once and appends the same bytes to every ready connection. Append-only
  updates (`Segment`, `Log`) are never coalesced.
- A connection whose outbound buffer exceeds `riffle::MAX_OUT` is dropped. It
  reconnects and resyncs from `Snapshot`; nothing is queued indefinitely.
- **Lanes are per connection.** Each `riffle::Conn` owns its lane set, the
  snapshot carries only that connection's rows, and `Update::Lane` /
  `Update::LaneRemove` are written straight to the owning connection's outbound
  queue. They never go through the bus: the bus encodes one frame and appends it
  to every client, so a lane update there would leak one UI's lanes into every
  other. A lane is also a claim on its pipeline (`Registry::attach`/`detach`,
  counted per runtime), and closing a connection releases every claim it held, so
  a UI that goes away cannot leave a watch-only runtime running.
- The playhead estimate is the reported position advanced by rate × elapsed time,
  recomputed from the last `StreamOpen`/`StreamUpdate`; `buffered_ahead_ms` is 0
  until the media lane pushes, and `Paused` is never reported until then.
  `Starved` is decided against the DVR archive's front, else the live playlist's
  oldest segment. `StreamSeek` cannot GOP-align yet, so it answers the position
  the runtime holds (the live edge) and the newest sequence, with `trimmed` false.
- Background jobs (GQL refresh, saves, update checks, avatars) finish on their
  own task and post through one kanal queue the loop drains. The loop's biased
  select puts the Hermes socket read first, so a completed websocket read is
  never dropped for a queued event.
- No `RefCell` borrow is held across an `.await` in a handler.

## Backend app

The registry stops being the top-level owner. A new app/backend struct owns the
Siphon `Worker` logic and the registry as a subsystem; the RPC and RTSP
listeners are tasks around it.

### Config

- The daemon owns `Config` (the follow list and its `record` switch, the
  recording defaults, the cached `account` and the `network` section) and its
  migrations. Everything a notification is made of moved out of it.
- Two files, one owner each: `config.json` in `%APPDATA%\com.iken.siphon`
  (`$XDG_CONFIG_HOME` on Unix) is the daemon's, `ui.json` in the same directory
  is a client's — display, notification policy, the per-channel switches and
  pins, and `connections`/`activeConnection`. The one secret is `auth.json` in
  the state directory (`%LOCALAPPDATA%` / `$XDG_STATE_HOME`), which the daemon
  reads and never puts on a command line. The module docs in `settings.rs` and
  `auth.rs` own the details.
- Reuse Siphon's config path so existing installs keep their channels; the UI
  stops touching the daemon's file.
- Save asynchronously on compio. The UI receives config in the snapshot and
  mutates it only through intents.

### GQL, Hermes and notifications

- Port Siphon's GQL and Hermes code into the daemon. compio already has
  `ws`/`ws-connect`; no second runtime.
- Hermes `stream-up` activates the desired monitor; `stream-down` stops the
  pipeline but keeps the monitor; title/game/viewcount events update
  `ChannelView`s.
- The GQL baseline is a **separate job from the socket connect**. A connect uses
  the channels already cached, so a failing first HTTP request does not block
  live notifications. A baseline is owed at startup and at every Hermes
  `welcome`; a failed one retries every minute **until a fetch succeeds**, even
  across a healthy socket. Success parks the clock, so a stable connection is
  never polled — but a reconnect always owes a fresh successful baseline.
- `ChannelDetail` carries the last broadcast id we announced, not just the
  active one: `stream-down` clears `stream_id`, but the last-seen id survives
  on the same detail (no side map). A GQL fetch that names a different id
  publishes a `Live` event with the fresh title even if the row already read
  live; repeating the same id does not.
- States we cannot verify against Twitch's backend (a notification on an
  unconfirmed or rejected topic, an event for an untracked channel, a malformed
  GQL user, a `stream-up` refresh that reports the channel offline) are logged
  as errors with an `impossible:` prefix. They are invariants, not assertions:
  the log is the only evidence when a row looks wrong.
- The daemon **publishes** transitions rather than deciding notifications:
  `stream-up`, `stream-down` and a title/game move each publish one
  `StreamEvent` (kind, `previous`, and the row as it stood), uncoalesced. The
  client owns the switches, the word filter and the mute window and raises the
  OS toast itself, so the notification center is client state and does not
  survive a window restart. This is safe because the UI autostarts at login and
  owns the daemon. The webhook in `notify.rs` stays: it reports
  the disk output's own conditions, not the user's notifications.
- The toast is raised from a dedicated thread the RPC worker feeds with
  clones of the `StreamEvent`s, never from the window's event pump: that pump
  is a reactive task polled by a frame's flush, and a window hidden in the
  tray (or started `--minimized`) draws no frames, so a toast raised there
  would wait for the window to be shown again. Both consumers call the one
  pure `notify::decide`, so center and toast agree. The thread initializes
  its own COM apartment on Windows (the toast crate initializes none) and
  re-reads `ui.json` per transition. The window logs to `ui.log` beside the
  daemon's log — a release build's stdout goes nowhere — and the daemon logs
  `rpc: client disconnected` beside its connected line. The tray likewise
  owns a thread (its window, pump and modal menu), posting actions to the UI
  thread; the fork's reactive wake flushes even a tray-hidden window, so
  posted work there does not wait for a paint.
- Until Hermes lands in the daemon, the same API works with an external bridge:
  a monitor is desired state, and activation is an explicit request/event.

### Record state and pipelines

There is no monitor set. The key is `(channel id, quality)`, the same pair `StreamKey` carries.

- A followed channel is a row with `record: bool` (mirrored from config),
  `stopped: Option<NonZeroU64>` (the broadcast id the user stopped) and lazily
  fetched variant data. `set_record` writes the bool; `monitor_live` is what
  Hermes `stream-up` and the reconnect baseline call.
- A one-shot recording is a pipeline started now and not persisted:
  `RecordOnce` resolves the channel and records the live broadcast.
- Stop writes the current broadcast id into `stopped`. A restream has a new id,
  so it is not suppressed; `stream-down` clears the latch and the fetched
  variant data.
- On DESCRIBE, a new runtime attaches the media engine immediately (a DESCRIBE
  is a viewer); `Runtime::upgrade()` is idempotent through `media_spawned`.
- No capacity check and no eviction: a runtime goes away when the last viewer
  leaves and nothing is recording. A scheduler with no consumers parks, so an
  idle stream costs neither polls nor fetches.
- Offline at activation: publish the error; the next Hermes event or
  `PipelineRestart` retries. No polling loop.

### Lifecycle

- `MonitorRemove` unpins. If nobody is watching and nothing is recording, stop
  the runtime; otherwise leave it and let the last viewer/recording release it.
- `force` is the only thing that disconnects viewers. Add a per-session close
  signal and a cancel-safe `select` in the RTSP read loop; `Session::kill()`
  closes the outbound channel and wakes both halves.
- `PipelineStop` stops the pipeline but keeps the monitor; `PipelineRestart`
  stops and re-resolves.
- Per-monitor `record` starts/stops the disk output on a live runtime. Disk
  introspection (runs, canonical progress, release) is phase 2: `DiskOutput`
  currently exposes only `stop`/`wait`, so it needs a shared metrics handle and
  a control channel.

## Telemetry

- `GlobalMetrics`: arena live slots, arena count, high-water mark, alloc
  failures, spool-cap failures, arena backoffs; downloader queue depth,
  capacity, in-flight count, retries.
- `StreamMetrics`, one per runtime: scheduler counters (manifest polls,
  failures, segment tail, prefetch tail, window size), segment ring (fixed
  size, scalars only), fetch outcome/bytes/elapsed/retries, last error. Media
  stats (sessions, position, live edge) are read from `Stream` accessors at
  snapshot time.
- `ToDownloader::FetchURL` gains an optional stats handle; the worker updates it
  on completion. `Writer` gains a published-byte accessor for the byte count.
- Never copy a `Segment` or a `Reader` into metrics: `Segment` contains a
  `Reader`, and cloning it pins arena slots. Copy scalars.
- The snapshot is built on demand from app state + registry + metrics; the
  update bus emits at the mutation sites.

## Crates

- `crates/shared` (package `siphon-shared`): everything both sides agree on. The
  `riffle` module holds the serde message types, the `postcard` codec, the frame
  decoder and the compio client — no ZGUI and no daemon internals. `settings`
  is the per-client schema a UI persists for itself, `store` the versioned-JSON
  file layer it and the daemon's config both read and write through.
- `crates/daemon`: the backend app and the RPC server module; `registry.rs`
  owns pipelines, `app.rs` owns everything else.
- `crates/ui` (`siphon-ui`, binary `siphon`): the ZGUI window presented through
  the Vulkan WSI/libplacebo renderer, the native tray and the Riffle worker. It owns the daemon lifecycle (`service.rs`): auto-start on launch and
  a process-level restart (`daemon.pid` in the app data dir, image-name check,
  `taskkill` fallback).
- `record` keeps its current pipeline and needs no protocol types.

## Tests

- Codec: roundtrip, partial header/payload, oversized frame, bad version,
  truncated postcard.
- Loopback server/client: Hello, GetSnapshot, intent ack, update delivery,
  slow-client disconnect.
- State projection: apply a snapshot plus a sequence of updates and compare
  against a freshly built snapshot (debug hash).
- Monitor lifecycle in `--debug`: add, activate, DESCRIBE upgrade, remove,
  restart; no network.
- `cargo clippy -p daemon --all-targets`, `cargo +nightly fmt`.
  No new unsafe in the RPC path, so no Miri requirement.

## Remote clients

Status: the carrier and its trust are implemented; the UI does not use them yet.
`config.json`'s `network.listen` binds QUIC listeners when non-empty, and a
client is admitted only after pairing (see "Identity and pinning").
`ui.json`'s `connections` and `activeConnection` exist and
`ClientSettings::remember_remote` writes them; nothing chooses a connection
from them yet, and the pairing screen does not exist. This is what the control
plane becomes when the UI is pointed at another machine.

### Local

The pipe/socket stays the local transport. It *is* the access control (pipe
DACL, 0600 socket), there is no listener on a machine that does not need one,
and `probe`, `ensure_running` and restart are built on it. `Connection::Local`
means "this install's endpoint", not "a URL that says loopback": trusting
loopback would let any local process impersonate a daemon.

### Remote

One QUIC connection per UI carries both planes: the control plane on a
bidirectional stream, media as datagrams on the same connection. No second
credential, no second listener. The datagram channel already works
(`Session::send_datagram` / `read_datagram` / `max_datagram_size`); the lane
that fills it does not.

The carrier is built in `siphon_shared::riffle::quic`. The daemon's identity is
one self-signed certificate and one key in the state directory
(`quic-cert.der`, `quic-key.der`, 0600 on Unix), made on first use and **stable
across restarts**: a new key is a new pin for every client. It logs the pin
once per bound address. The pin is the SPKI's SHA-256 as lowercase hex, so a
re-issued certificate with the same key would not be a false alarm.

The client installs a `rustls` `ServerCertVerifier` that accepts a certificate
only if its SPKI hashes to the pin; the TLS handshake signature is still checked
against the presented certificate through rustls' own verifier. The pin is 64
hex characters, with an optional `sha256:` prefix. A mismatch is a
typed `quic::Error::PinMismatch` carrying both pins; an empty pin is
`PinMissing` before any packet is sent. `Client::connect_quic(endpoint, pin,
identity, version)` takes the pin as a parameter; the pairing screen keeps it,
and `Client::connect_quic`'s sibling `riffle::Pairing` is the flow that produces
it (below).

One bidirectional stream is the control plane. On accept, the daemon wraps the
read and write halves in the same `AdminStream` the pipe uses and puts it on the
same kanal queue, so the app loop, the handshake, the snapshot and the intents
run unchanged; a connection that opens no stream costs one waiting task and
nothing else. The `--no-admin` flag disables both carriers.

`network.listen: Vec<String>` is the only switch. Empty means no UDP listener at
all, and a local install uses the pipe. Non-empty binds those `host:port`s, and
**remote clients get full capability** — `ApplyUpdate` and `SetRecordDir`
included, because the operator of a remote daemon is the same person. There is
no per-intent capability gate; the gate is `listen.is_empty()`, and
`RemoteCapability` is deleted. Nothing binds loopback QUIC on the daemon's
behalf: the pipe is the local transport.

A subtlety worth keeping: quinn does not announce a bidirectional stream to the
peer until the stream carries bytes. The client writes its `Hello` immediately
after `open_bi`, which is what completes the server's `accept_bi`.

### Identity and pinning

- A self-signed certificate per side, no CA. The pin is the SPKI's SHA-256: the
  key, not the certificate wrapper, so a renewal is not a false alarm. The
  daemon's is in its state directory (`quic-cert.der`, `quic-key.der`); the
  client's is in its own app data directory (`quic-client-cert.der`,
  `quic-client-key.der`), both 0600.
- The client presents its certificate on every connection and the daemon
  demands one (`ClientCertVerifier`, `client_auth_mandatory`). Its SPKI must be
  in `peers.json` in the daemon's state directory:
  `{ "peers": [ { "id", "name", "spki", "added_ms", "last_seen_ms" } ] }`,
  written pretty so editing it by hand is the supported path. Deleting an entry
  is revocation; the daemon re-reads the file once a second into the verifier's
  snapshot, so it takes effect on the next connection without a restart — and
  adding one by hand works the same way. The verifier never touches a file:
  rustls calls it synchronously on the reactor thread, so it reads an in-memory
  snapshot (`TrustSnapshot`) and the loop's tick (`Trust::refresh`, `compio::fs`)
  publishes a new one when the parsed value changes. A refresh that cannot
  parse `peers.json` logs and keeps the previous snapshot; only startup treats
  it as fatal.
  `id` is the first 16 hex of `spki`; `last_seen_ms` is refreshed at most once a
  minute. A malformed file is a startup error, never a silent empty allowlist.
- Pairing is a typed code, not a pasted string, and it exists because the
  allowlist starts empty: while a window is open the verifier also admits a key
  that is *not* in `peers.json`, and that provisional connection may send
  exactly one `ClientMessage::PairConfirm { sas, name }` and nothing else.
- The window is `pairing.json` in the state directory — a file, because
  `siphon-daemon pair` is a second process from the daemon that owns the
  listener. `pair` writes the window (120 s by default), prints
  `network.listen` and the daemon's pin, and waits. The daemon's listener
  publishes the attempt's code there as the handshake completes and logs it;
  `pair` prints it, asks `y/n`, and writes the answer back. The daemon adds the
  key only if the client's code repeats its own **and** the operator approved
  that exact code, so approve in the terminal before confirming in the UI;
  either answer ends the attempt. A different handshake during the same window
  replaces the attempt and clears the answer, so an old `y` cannot admit it.
- The code (`XXX-XXX`, Crockford base32 so no letter is ambiguous) is derived
  from the TLS exporter (`export_keying_material`, label
  `EXPORTER-siphon-riffle`, context `riffle/1 pairing`) with both SPKI hashes
  mixed in, then truncated to 30 bits. The exporter is bound to the whole
  transcript including both certificates, so an active MITM — two handshakes,
  two transcripts — produces two different codes and cannot relay the
  comparison. A fallback of `truncate(H(H(server_spki) || H(client_spki)))`
  would be equal on both of its legs and would detect only a wrong key.
- A provisional connection that has not confirmed by the window's end is
  dropped, and so is any message on it other than `PairConfirm`. A successful
  pairing closes the window and the connection becomes an ordinary one
  (`Welcome` plus the snapshot).
- A `y` with a matching code is the whole enrollment: afterward the client
  stores the daemon's pin in `ui.json`'s `Connection::Remote::fingerprint`
  (`ClientSettings::remember_remote`), and a mismatch there is a refusal, never
  a "connect anyway". The client half is `riffle::Pairing` — `begin` completes
  the handshake and stops so the code can be shown, `sas()` is what the screen
  displays, `confirm(name)` sends it — over an identity from
  `service::identity()`.
- The screen is the **Remote daemon** section of the right-rail Settings tab.
  Three fields (address, daemon key, code) and one button,
  because two facts come from the terminal and one from the handshake: `pair`
  prints `daemon key:` and the `address:`, and only after the UI has connected
  does it print `pairing code:`. So the button is a **two-step** one — the first
  press queues `Intent::PairBegin` (spawned, so the update stream keeps flowing),
  the worker answers `UiEvent::PairCode`, the panel shows the code and relabels
  the button `Confirm`, and the second press sends the typed code as
  `Intent::PairConfirm`. The worker compares it with its own `sas()` before
  spending the one attempt, so a mistyped code tears the provisional connection
  down and nothing reaches the daemon. A success is `UiEvent::Paired`: the
  window calls `remember_remote` and saves `ui.json`, and the worker returns
  `End::Paired(Target::Remote)` from the served connection and reconnects there.
  The client identity's public key is what the daemon pins in `peers.json`; the
  daemon key is not optional input, because `Pairing::begin` verifies the
  daemon's SPKI against it — there is no first-use trust.

### What remote costs

- `ensure_running` must not spawn, and `restart` cannot be process-level: the
  tray Restart degrades to an RPC exit request, or to "go restart it there".
- `probe` needs a connect plus handshake with a timeout, and "unreachable" must
  be distinguishable from "wrong fingerprint".
- Applying an update runs an installer on the daemon's machine. That is the
  operator's own machine, so it is allowed; the blast radius is still different
  from a local update's.
- No NAT traversal, no rendezvous. An address and a port, plus "use a tailnet or
  forward a port", is the honest scope.

### Version skew

One build today, two machines later. Because every install carries a daemon, a
mismatch is never a dead end — the UI can fall back to its own local daemon. So
the contract is exact-match `PROTOCOL_VERSION` with both versions named in the
refusal, rather than compatibility shims.

The protocol version now gates framing as well as messages, so a mismatch that
slipped through would be a corrupt picture rather than a clean error: gate on
the handshake, never open media before `Welcome`, and carry a capability set
(media framing, HDR, what the client can decode) because the two machines'
renderers genuinely differ.


## Open questions

- Update checking/applying: daemon or UI? Applying an installer restarts processes.
- Launch model: settled — the UI autostarts at login and starts the daemon.
  There is no service and nothing runs while the user is logged out; the
  installer's Run value and `--minimized` are in `notes/windows-installer.md`.
- Multiple UI clients: the protocol supports it, but only one tray/window is
  expected; decide whether to enforce single-instance at the RPC layer.
- Disk API shape: run listing, release semantics and canonical progress.
- Video/HDR: separate note; see below.

## Gotchas

- One thread, one reactor. A blocking send is a deadlock. `try_send` + writer
  task + control queue.
- Never hold a registry/app `RefCell` borrow across an `.await`.
- Updates are complete entity values; do not turn them into per-field patches.
  Coalesce by entity, never drop a revision silently.
- Do not put `Rc<Stream>` or `Reader` in events or snapshots; copy scalars and
  use `Weak` subscribers.
- `pinned` must be checked in every eviction path, or the first DESCRIBE drops
  every monitor-only runtime.
- `StreamKey` is `{ channel, quality }`: the channel id is the identity the
  daemon already holds in `config.channels[].id`. A login appears only where a
  user or an RTSP URI names one, and the UI resolves it for display from its
  channel list.
- Quality is part of `StreamKey`; a quality change is remove + add, with
  `force` if the old viewer must go.
- The UI never writes config; the daemon acks an intent and publishes the
  resulting config update.
- Hermes viewcount traffic can be frequent; coalesce `ChannelUpsert` per channel
  before the writer.


# Part III: the UI

## UI and video context

The window has two modes selected from the top bar: **Manage** is a two-column
desk — the channels panel (per-row status ball, notify/record switches, Watch,
pin/remove) with a tabbed right rail (**Recordings** with live `PipelineView`
rows and the one-off `RecordOnce` form, **Notifications** with the client
notices and the daemon log ring, **Settings** with the word filter, display,
notification and recording-directory controls, remote-daemon pairing and the
read-only account row). **Watch** is the fullscreen-first wall: up to nine live
channels as equal 16:9 placeholder tiles (no decoder yet), sync groups and
candidates in the bottom strip, and an in-flow chat dock with honest
not-connected states for chat and points. zgui-ui controls are themed through
one `ThemeProvider` token block in `css.rs`'s `THEME_CSS`, so switches, inputs,
selects, menus and toasts share the hand-written palette.
The top bar and window controls are client-side decorations; the palette and
component contract are in `notes/ui-design-direction.md`.

The UI is ZGUI (fine-grained `reactive_graph` signals); `Snapshot`/`Update` map
onto the reactive state, and the protocol stays free of ZGUI types.
**The DXGI description below is historical.** The Windows chain is gone; both
platforms now use `chain/wsi.rs` with libplacebo owning the swapchain. The renderer
is the video spike's path without the video: ZGUI renders into a `Bgra8Unorm`
texture, libplacebo composites it into a DXGI `FLIP_DISCARD` backbuffer
(three buffers, frame-latency waitable object, interval 1), and DXGI presents.
The swapchain is imported into Vulkan with `pl_vulkan_import`, so there is no
`VkSurfaceKHR`/`VkSwapchainKHR`. A drag emits an extent per resize event, so
the presentation is rebuilt on the per-frame path and has to be cheap. The ZGUI
texture and the inner renderer are rebuilt for the exact window extent every
time, which is what makes the content reflow at the display's rate. The chain's
backbuffers are the expensive part (`ResizeBuffers` costs ~3-6 ms), so the chain
is sized in two steps rather than one:

- **At rest** it is the window's own extent (`dxgi::idle_canvas`), presented 1:1
  at its top-left. 1000x760 costs 9 MB of backbuffers where a virtual-screen
  canvas cost 77 MB, and nothing is scaled or cropped.
- **While the size is moving** it covers the monitor the window is on
  (`dxgi::resize_canvas`, from `MonitorFromWindow`), grown when an event first
  outgrows it. `ResizeBuffers` is paid once at the start of a drag; every event
  after that is a repaint of the interface texture alone. `DXGI_SCALING_NONE`
  makes DWM show the chain's top-left corner cropped to the window, and the
  overlay stretches the UI's edge texels over the rest, so the area a growing
  window uncovers is the page background rather than black for the frame before
  the new extent is drawn.
- **`SETTLE` (400 ms) after the last event** the chain shrinks back to the window
  in `UiRenderer::draw`. The interface texture is kept and composed whole, so
  the new backbuffers need nothing painted into them first; measured, the shrink
  is ~3 ms. It waits while the desktop has the mouse captured — a live drag or
  border resize — and re-arms the deadline instead, so it happens once the drag
  is over. `ResizeBuffers` in the middle of a drag is the one moment this drawing
  was seen to lose the device (below).

So a drag costs two chain resizes: the monitor one (~5 ms) when it starts and the
window one (~3 ms) after it stops. A pause in the middle of a drag looks like the
end of one and pays the same two.

`DXGI_SCALING_NONE` fills whatever part of the client area the chain does not
cover with the chain's *background color*, which defaults to opaque black —
not with the window's background brush, and not with the page color. An
occasional one-frame black bar across the client area during a live resize was
tracked down to that fill and nothing else in the path can produce pure black:
a flip-model `Present` is atomic, the canvas is drawn whole before it, and the
UI texture is rebuilt and fully damaged on the resize frame. `SetBackgroundColor`
puts the page color (`#12141a`) in that slot, so whatever the compositor fills
is the page rather than a black bar. A window-class background brush is set to
the page color as well, for `WM_ERASEBKGND` paths. (The chain-size and
background knobs that made those two fills visible on demand were removed once
the causes were known.)

The D3D12 device, command queue and DXGI factory are created once per window by
`dxgi::D3d12` and shared by every swapchain. Recreating them per resize cost
~280 ms, almost all of it `D3D12CreateDevice`, which is what made a drag crawl.
The dev profile optimizes the dependencies (ZGUI's layout and paint, wgpu, the
Win32 bindings) and `siphon-ui`, because a drag is a CPU-bound frame loop.

A rebuild replaces nothing until its replacement exists. It used to free the
interface view first; when the renderer for the new extent could not be built,
the frame that followed composited through the freed texture, and libplacebo
took the process down with it. `renderer_supplied` asking `SharedGraphics` for
a device that has been lost is the way that happens, so the failure is reachable
from a real state and not only from a bug in this file.

Closing the window puts it away in the tray: ZGUI's close request is vetoed and
the surface hidden, and the tray's Open (or a second launch of the program, which
posts the same message) shows it again. Two facts about this platform decide how
the hidden state is handled:

- ZGUI's `occluded` signal never comes true on Windows, because winit's Windows
  backend emits no `Occluded` event.
- A hidden window is handed no frames at all: winit paints visible windows only,
  and "a window that is hidden later waits for the paint that shows it again".
  Nothing that runs in a frame — the 100 ms interval included — runs while the
  window is in the tray.

Hiding therefore ends with `SetProcessWorkingSetSize(-1, -1)`, not with a chain
park. What a window makes resident is mostly driver code and first-frame work it
never touches again: the measured private working set goes from 134 MB to about
1 MB while hidden, and only ~2-5 MB faults back when the tray shows the window.
From inside, the window never sees the difference; from Task Manager it is the
difference between a tray app and a browser tab. Only a hidden window asks:
on a visible one the same call would turn the next pointer move into faults.

The swapchain is deliberately *not* released on hide, and the reason is a
measurement that corrected an earlier one. `ResizeBuffers(1, 1)` does give the
chain back, and every re-import of the three backbuffers raises the process's own
GPU accounting by about three times the chain — 9 MB of chain at rest, so ~27 MB;
a drag's monitor chain is 25-44 MB, so ~75-130 MB — and none of it comes down.
It looked like a leak and was written up as one. It is not: over 40 chain resizes
the *process* counter went 89 MB -> 1,207 MB while the adapter's dedicated usage
stayed flat (7,086 MB -> 7,070 MB), and `VK_EXT_memory_budget` reports each
import and its free balancing to the byte. What grows is per-process attribution
for imported resources; after a day of dragging, Task Manager would show
gigabytes this process does not hold. The chain stays, and the working set — the
number the tray is judged on — is handled by the trim instead.

Worth knowing: a drag re-imports the chain twice (monitor at the start, the
window at the end), so its accounting climbs ~100-160 MB per drag while device
memory does not move.

One `DXGI_ERROR_DEVICE_REMOVED` was seen in a scripted stress of the two-step
sizing: the settle shrink's `ResizeBuffers` succeeded, the `Present1` after it
came back with the device gone, and every frame after that retried the same
failing `ResizeBuffers` — which reads as a frozen window. Two things came out of
it. The shrink no longer runs while the window holds the mouse capture; and
`DxgiSwapchain` latches a removed device (`is_removed`), logs one error and stops
asking, so a removal degrades to a window that stops updating instead of one that
freezes. It has not been seen again in repeated stress, so the capture guard is a
precaution rather than a proven fix.

Tray actions run in the tray's window procedure, not through a channel, for the
same no-frames reason: an action queued for a frame would wait for the window it
was meant to open. The procedure calls the handler the window installs, so Show,
Restart and Quit all work while hidden — Quit wakes the loop through ZGUI's own
command waker.

The window icon is set from the bundled `icon.ico` with `WM_SETICON` (a small
image for the title bar, a large one for Alt-Tab and the taskbar, each the size
the desktop asks for). The `.ico` rather than `icon.png` because the window wants
an `HICON` and the file already holds the images Windows asks for; the PNG would
need a decoder to become the RGBA rows `Surface::set_icon` takes.

The executable carries that icon as an `RT_GROUP_ICON` resource, linked in by
`crates/ui/build.rs` (`llvm-rc` writes a `.res`, `rustc-link-arg-bins` puts it on
the link line). Explorer's file icon, the shortcuts the installer writes, a
pinned task-bar button, the Apps & features entry and Task Manager read the
image's resources rather than the running window's, so without it the file is the
generic application and a pinned button has no logo. Which image to make is the
file's own directory — 16-byte entries naming width, height, length and offset —
not `LookupIconIdFromDirectoryEx`, which parses a resource *group* directory
(14-byte entries, resource ids where file entries hold offsets) and answers an id
that indexes nothing in the file. The bits are copied to a heap buffer first:
`CreateIconFromResourceEx` wants them DWORD-aligned and an entry begins wherever
the directory says. The bundle's images are PNG-compressed, which Vista and later
accept.

What the window costs, measured rather than guessed (debug build, private
working set as Task Manager's Memory column reports it):

| what | private working set | commit | VRAM |
| --- | --- | --- | --- |
| a process that creates only this wgpu Vulkan device | 45 MB | 260 MB | 200 MB |
| the same window on ZGUI's own wgpu renderer | 133 MB | 466 MB | — |
| this window, `MemoryHints::Performance` (the default) | 138 MB | 418 MB | 474 MB |
| this window, `MemoryHints::Manual { 4..8 MiB }` | 134 MB | 228 MB | 247 MB |
| the same window hidden in the tray | ~1 MB | 228 MB | 247 MB |

So the presentation layer (`dxgi.rs`, `placebo.rs`) is about 5 MB of the working
set, and everything else is what a GPU UI is: the Vulkan instance and device the
driver sets up for any client, and ZGUI's renderer, text engine and scene, whose
own textures are 12 MB (composed target 3.1 MB, atlases 5.2 MB, buffers 0.6 MB,
interface 3.0 MB). The daemon has none of it: 4 MB, because it is sockets and
buffers.

`MemoryHints::Manual` with 4-8 MiB suballocation blocks is the allocator's own
half of that: `Performance`, the default, has gpu-allocator carve 128 MiB device
and 64 MiB host blocks, which is where the 190 MB of commit and 111 MB of VRAM
above came from. wgpu's `MemoryUsage` scores the same here; `Manual` states the
block size this UI actually wants.

The inner renderer's atlas textures are moved onto the replacement: the atlas*policy* (which tile holds which glyph) lives in the window's content cache,
above the renderer, and it believes every tile it placed is resident. A fresh
empty atlas would therefore draw the rectangles and nothing else — the scene
still names glyph tiles no texture backs. The color space, HDR metadata and SDR
white point are decisions about the display and survive a resize; only a window
that moved to another output changes them, which is the next feature's problem.
There are no external textures to lose: RPC events are drained by a 100 ms
`set_interval` in the view, not by a surface pump. That interval checks the
channel before touching the state, so an idle tick costs nothing. The protocol is incremental — an `Update` names one
entity and carries it whole — so the signals *are* the state: `riffle::UiState`
holds one per thing the view draws and applies an update to the signal it names.
A snapshot exists only for the first connect and a reconnect. That is what makes
ZGUI's reactivity pay: a viewer count touches `channels` alone, and no closure
clones the login list to read the connection label.
HDR is off for
now (`HdrMode::Off`), but the SDR white point comes from WinRT's
`AdvancedColorInfo`;
the video pass and HDR transfer functions are the later work.

ZGUI's `surface` element is the video seam: a producer with its own cadence gets
the shared `wgpu::Device`/`Queue`, creates textures on that device and
`present`s them; ZGUI composites them as external textures. The SDR player can
use that directly. For HDR/DXGI, the UI is rendered offscreen and libplacebo
composites video + UI into an imported DXGI backbuffer. That path has no CPU
copies: ZGUI's normal full-frame GPU blit is the only copy, and it can be
removed by exposing the composed `SceneTexture`; the UI overlay is one
libplacebo pass. libplacebo imports the same Vulkan device via
`pl_vulkan_import`; it requires `hostQueryReset` and `timelineSemaphore`, which
wgpu 29.0.4 does not enable by default. ZGUI pins wgpu 29.0.4/ash 0.38, so the
existing video plan's wgpu 30.0.1 patch must be rebased. Write this up in a
separate `notes/video-decode.md` when the player work starts.
