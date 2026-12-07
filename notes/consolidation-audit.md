# Consolidation and state-machine audit

Status of the "fix every reviewed redundancy and implicit state machine" goal.
Green tests and clippy prove the changes so far are sound; they do **not** prove
the review list is exhausted.

## Closed

| Reviewed item | Commit(s) |
|---|---|
| Two demuxer sample models → `media::{Sample, SampleStore}` | `lmxuyotz` |
| Duplicate `FetchOutcome`, `InitSegment`/`DvrMap` | `olwpmklu` |
| Wake primitives consolidated (`CellWake`/`WakeList`) | `wlyzospx`, `pkpxznsz`, `znnkqkup` |
| `SegmentMeta` across playlist, scheduler, DVR, metrics | `ltpuwvlu` |
| Registry recording settings shadow | `qvpnrupq` |
| Metrics/view DTOs derived with `From` | `tlpspkyo` |
| Hermes socket state → one enum | `kzokutrv` |
| DVR source URL/timeline bound together | `uskupwsm` |
| Pairing window `Open`/`Closed` and one clock domain | `kywktuqm`, `ytuzmprx` |
| Pairing decision kept with its attempt | `oykqoxzz` |
| StreamRuntime stopped latch / consumers ownership | `kztoqolw`, `rszzyvkk` |
| WebSocket fragment state | `rvrmlwuv` |
| Save state | `mrlozspy` |
| Update job named instead of a busy flag | `xyktsnly` |
| Riffle write ownership / handshake phase | `untxmvut`, `kkqxnlmp` |
| TS PES buffer state | `tulnotvm`, `zzmryuqn` |
| Scheduler playlist window | `uunuqtxq` |
| UI present phase / restart phase machine | `ytlwpnon`, `uxsqplx`, `kwlyklqp` |
| Disk record locations and projections | `tzrskmzt`, `plqwpppx` |
| Disk resume/fetch/stall and run file bookkeeping | `qytqootu`, `qoztlqvx`, `pkvymtnt`, `qlrvlmol` |
| `Generation` epoch token | `lsmpvrqt` |
| `Watch` value/generation/waiter | `klosmysl` |
| PDT and unknown live edge as `Option` above formats | `qsxrkrzp`, `mvwsquuw` |
| Unbounded channels bounded or documented | `rrmzmxvz`, `sntnwvnt`, `ummruztp` |

## Open

- **Time/position newtypes** (`BroadcastMs`/`WallMs`): not done. `Clock`,
  `Resume` and origins are grouped, but millisecond fields remain bare
  `u64`/`i64`.
- **Codec/init configuration**: only partially unified (shared `AudioConfig`,
  `H264Params::video_config`, documented projections). Multiple internal
  representations remain.
- **Identity**: `StreamId`/`StreamKey` and disk `stream_id` vs broadcast id are
  not fully collapsed.
- **Sentinel zeros**: PDT and live edge are `Option`; `timestamp_ms == 0` and
  timeline-relative map indices still carry implicit meaning.
- **Timeline snapshot identity**: derived values cross `DvrTimeline`
  snapshots without a token.
- **Property/sequence testing**: several state machines have sequence tests,
  but model-based/property tests are absent.
- **Cancel-safety contract**: still comments, not types or tests.
- **Disk live-side grouping**: `Phase`/`DvrCursor` are enums, but the wider
  `LiveSide` set (edge, origin, discontinuities, pending) is not one value.

## Suggested next steps

1. Timeline snapshot token, so a derived map index or segment position cannot
   outlive the snapshot it came from.
2. `BroadcastMs`/`WallMs` newtypes at the disk plan and DVR boundaries.
3. One internal codec-config representation with conversions only at the wire
   and on-disk edges.

## Last verified baseline

At the time of writing: daemon 210 passed / 1 ignored, shared 52, UI 29;
`cargo clippy --workspace --all-targets -- -D warnings` clean.
