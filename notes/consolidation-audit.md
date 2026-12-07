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
| Timeline snapshot identity (shared `Rc<InitMap>`, no index across refreshes) | `4b4037c5` |
| Identity: `PipelineId` vs `StreamKey`, disk `broadcast_id` | `ykvwowms`, `4414d5f8`, `2b2d5642` |
| Disk live side grouped (`LiveSide`) | `04a2c932` |
| Time/position newtypes (`BroadcastMs`, `WallMs`) | `2098d540` |
| Sentinel zeros: PDT is `Option<WallMs>`, live edge `Option`, maps are `Rc<InitMap>` | `qsxrkrzp`, `mvwsquuw`, `4b4037c5`, `2098d540` |
| One codec-config value (`CodecConfig`, shared `StreamConfig`) | `200de61f` |
| Property/sequence tests (every frame split, every timeline segment) | `e8143178` |
| Cancel-safety of the wake latch and the job receive | `e8143178` |

## Open

None. Every reviewed item is closed above. The remaining splits that stay are
format boundaries (wire protocol, on-disk index, UI state) or documented
projections (per-`traf` params, SPS/PPS accumulator), not parallel models.

## Suggested next steps

None for this audit; a new review would start a new list.

## Last verified baseline

At the time of writing: daemon 213 passed / 1 ignored, shared 52, UI 29;
`cargo clippy --workspace --all-targets -- -D warnings` clean.
