# TODO

- [x] clean up logging and error handling
- [ ] parse com.amazon.ivs.unavailable-media in multivariant playlst, see if it's anything other than ertmpaudio1 (pretty sure this is the vod audio track u can send twitch to avoid mutes)
- [ ] test discontinuities on an fmp4 stream
- [ ] capture a portrait stream + public VOD (DVR variant set, PDT) for the disk recorder
- [ ] bring down binary size
- [ ] figure out how big the unbounded channels actually get, and bound them
- [ ] some protocol to monitor and control daemon mode. obvious is a rest api but that's not realtime, and also shitty
- [ ] move from clap to bpaf (evaluate first)
- [ ] Hermes WebSocket listener to automatically start recording
- [ ] include hermes updates in recorded index, possibly even chat and other stuff (redeems, bits, the horse animation)
- [ ] disk-backed riffle  seeking (read index/segs; stop the DVR refresh when disk is on) — blocked on the video implementation, wait for that
- [ ] fMP4 / HEVC / AV1 riffle output
- [ ] Discord webhook sender behind notify()
- [ ] support recording non-live (VOD/ended) streams — the recorder only follows live broadcasts today; prerequisite for muted detection
- [ ] detect muted DVR segments and set index flags bit 0 — after this round; unmute ladder: strip -muted from the segment URL (384-muted.ts -> 384.ts) and retry, then the audio_only m3u8, then 360p -> 160p and extract the audio (lower quality)

  

