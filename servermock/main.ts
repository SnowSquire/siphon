import { readFile } from "node:fs/promises";
import { createServer, type ServerResponse } from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { gunzipSync } from "node:zlib";
import { xxh3 } from "@node-rs/xxhash";
import { startChat } from "./chat.ts";
import { notifyPointsEarned, startHermes } from "./hermes.ts";

// The legacy TS fixtures are one flat segment set shared by both advertised
// groups. fMP4 fixtures carry a real init + fragment set per group, so the mock
// picks the group from the playlist path: landscape must never serve portrait's
// HEVC bytes. Both shapes are read from one manifest; `groups` selects fMP4.

interface Chunk {
  index: number;
  file: string;
  start_ms: number;
  duration_ms: number;
  pdt_ms: number;
}

interface Live {
  index: number;
  file: string;
  start_ms: number;
  duration_ms: number;
  sequence: number;
  chunk: number;
}

interface GroupFixture {
  /** Init segment path, relative to SEGMENTS_DIR. fMP4 only. */
  init?: string;
  /** Twitch's closing empty entry: no media, but it declares a second. */
  eos?: { file: string; start_ms: number; duration_ms: number };
  /** `#EXT-X-STREAM-INF` attributes for the master, from the capture. */
  streamInf?: string;
  live: Live[];
  chunks: Chunk[];
}

interface Manifest {
  source: string;
  pdt_origin_ms: number;
  groups?: { landscape: GroupFixture; portrait: GroupFixture };
  /** Legacy flat TS fixture fields. */
  live?: Live[];
  chunks?: Chunk[];
}

interface Entry {
  /** Assigned when the playlist is emitted: ads shift the live sequence. */
  sequence: number;
  start_ms: number;
  duration_ms: number;
  title: string;
  url: string;
  ad: boolean;
  disc: boolean;
  live?: Live;
}

interface DvrGroup {
  index: number;
  start_ms: number;
  duration_ms: number;
  pdt_ms: number;
  disc: boolean;
  /** Real captured chunk (default), or the live pieces to concatenate. */
  file?: string;
  pieces?: Live[];
}

interface Group {
  fixture: GroupFixture;
  initPath?: string;
  eosPath?: string;
  realEntries: Entry[];
  adEntries: Entry[];
  adSkipped: Set<number>;
  dvrGroups: DvrGroup[];
  streamDuration: number;
  /** Absolute URL paths, not origin-prefixed yet. */
  livePath(live: Live): string;
  chunkPath(index: number): string;
}

// Fixtures are never committed. The capture-derived segments live under
// `captures/servermock/` (gitignored); `SEGMENTS_DIR` points the mock at any
// other build of them, e.g. `captures/servermock-fmp4/`.
const SEGMENTS_DIR =
  process.env.SEGMENTS_DIR ??
  fileURLToPath(new URL("../captures/servermock", import.meta.url));
const manifest: Manifest = JSON.parse(
  await readFile(path.join(SEGMENTS_DIR, "manifest.json"), "utf8"),
) as Manifest;

const FMP4 = manifest.groups !== undefined;
const fixtures: Record<string, GroupFixture> = FMP4
  ? (manifest.groups as Record<string, GroupFixture>)
  : { ts: { live: manifest.live!, chunks: manifest.chunks! } };

// Wall-clock multiplier for the simulated broadcast. Set SPEED=1 to replay at
// real time (the daemon's pacer honors it); the default races ahead.
const SPEED = Number(process.env.SPEED ?? 8);
// Pretend the broadcast started this many milliseconds ago, so the debug loop
// joins mid-broadcast and exercises prefill/holes/copies.
const START_MS = Number(process.env.START_MS ?? 0);

function envNumber(name: string): number | undefined {
  const raw = process.env[name];
  if (raw === undefined || raw === "") {
    return undefined;
  }
  const value = Number(raw);
  return Number.isFinite(value) ? value : undefined;
}

const LIVE_WINDOW_MS = envNumber("LIVE_WINDOW_MS") ?? 30_000;
const AD_AT_MS = envNumber("AD_AT_MS");
const AD_LEN_MS = envNumber("AD_LEN_MS") ?? 30_000;
const AD_DISC = (process.env.AD_DISC ?? "1") !== "0";
const DVR_403_BEFORE_MS = envNumber("DVR_403_BEFORE_MS");
// Extra simulated publish lag for the DVR playlist, on top of a chunk having
// fully landed. Models the public archive taking up to a minute to appear
// after a broadcast starts, so a late-join test can start with no DVR at all.
const DVR_LAG_MS = envNumber("DVR_LAG_MS") ?? 0;
const DISC_AT_MS = envNumber("DISC_AT_MS");
const CHUNK_SEGS = Math.max(0, Math.floor(envNumber("CHUNK_SEGS") ?? 0));

const session_id = String(Math.floor(Date.now() * 1000 + Math.random() * 1000));

// Both groups share one simulated timeline in TS mode, so the same generators
// serve both; only the advertised paths differ. The extra aliases are the
// per-variant URLs the daemon derives from STABLE-VARIANT-ID when it walks the
// master playlist (`chunked` is the debug landscape id). In fMP4 mode each
// alias maps to its group's own init and fragment bytes.
const LIVE_PATHS = new Set([
  "/index.m3u8",
  "/chunked.m3u8",
  "/portrait.m3u8",
  "/1080p60-portrait.m3u8",
]);
const DVR_PATHS = new Set([
  "/index-dvr.m3u8",
  "/chunked-dvr.m3u8",
  "/portrait-dvr.m3u8",
  "/1080p60-portrait-dvr.m3u8",
]);

function basename(file: string): string {
  return file.slice(file.lastIndexOf("/") + 1);
}

function pad(n: number, width: number): string {
  return String(n).padStart(width, "0");
}

function iso(date_ms: number): string {
  return new Date(date_ms).toISOString();
}

function currentContentMs(spark_time_ms: number): number {
  const now = Date.now();
  const sim_now = spark_time_ms + (now - spark_time_ms) * SPEED;
  return Math.min(sim_now - spark_time_ms, streamDuration);
}

function segmentComplete(segment: Live, content_now: number): boolean {
  return content_now >= segment.start_ms + segment.duration_ms;
}

/** #EXT-X-DISCONTINUITY before the first entry at/after DISC_AT_MS. */
function markDiscontinuity<T extends { start_ms: number; disc: boolean }>(
  entries: T[],
): void {
  if (DISC_AT_MS === undefined) {
    return;
  }
  const first = entries.find((entry) => entry.start_ms >= DISC_AT_MS);
  if (first) {
    first.disc = true;
  }
}

function buildDvrGroups(fixture: GroupFixture): DvrGroup[] {
  if (CHUNK_SEGS > 0) {
    // Re-chunking after a restart: group live pieces by count, not by the
    // captured chunk boundaries. Absolute times — not group numbers — line up.
    const groups: DvrGroup[] = [];
    for (let i = 0; i < fixture.live.length; i += CHUNK_SEGS) {
      const pieces = fixture.live.slice(i, i + CHUNK_SEGS);
      const last = pieces[pieces.length - 1];
      groups.push({
        index: groups.length,
        start_ms: pieces[0].start_ms,
        duration_ms: last.start_ms + last.duration_ms - pieces[0].start_ms,
        pdt_ms: fixture.chunks[pieces[0].chunk]?.pdt_ms ?? manifest.pdt_origin_ms,
        disc: false,
        pieces,
      });
    }
    markDiscontinuity(groups);
    return groups;
  }

  const groups: DvrGroup[] = fixture.chunks.map((chunk) => ({
    index: chunk.index,
    start_ms: chunk.start_ms,
    duration_ms: chunk.duration_ms,
    pdt_ms: chunk.pdt_ms,
    disc: false,
    file: chunk.file,
  }));
  markDiscontinuity(groups);
  return groups;
}

const groups: Record<string, Group> = {};
/** URL path -> emitted section, shared by the request router. */
const liveByPath = new Map<string, { group: Group; live: Live }>();
const chunkByPath = new Map<string, { group: Group; dvr: DvrGroup }>();
const initByPath = new Map<string, Group>();
const eosByPath = new Map<string, Group>();

function makeGroup(name: string, fixture: GroupFixture): Group {
  const base = FMP4 ? `/${name}` : "";
  const livePath = (live: Live): string =>
    FMP4 ? `${base}/live/${pad(live.index, 6)}.m4s` : `/${basename(live.file)}`;
  const chunkPath = (index: number): string =>
    FMP4 ? `${base}/chunks/${pad(index, 3)}.m4s` : `/dvr/${index}.ts`;
  const initPath = FMP4 ? `${base}/init.mp4` : undefined;
  const eosPath = FMP4 && fixture.eos ? `${base}/eos.m4s` : undefined;
  const streamDuration = fixture.live.length
    ? fixture.live[fixture.live.length - 1].start_ms +
      fixture.live[fixture.live.length - 1].duration_ms
    : 0;

  /** All live segments, as playlist entries with a stable absolute timeline. */
  const realEntries: Entry[] = fixture.live.map((live) => ({
    sequence: live.sequence,
    start_ms: live.start_ms,
    duration_ms: live.duration_ms,
    title: "live",
    url: livePath(live),
    ad: false,
    disc: false,
    live,
  }));

  // An ad break replaces real content in the live playlist only. The DVR
  // playlist always keeps the real chunks, so a live recorder sees a gap that
  // the DVR side can fill. The timeline keeps advancing during the break.
  const adEntries: Entry[] = [];
  const adSkipped = new Set<number>();
  if (AD_AT_MS !== undefined && AD_LEN_MS > 0) {
    const ad_end_ms = AD_AT_MS + AD_LEN_MS;
    for (const live of fixture.live) {
      if (live.start_ms < ad_end_ms && live.start_ms + live.duration_ms > AD_AT_MS) {
        adSkipped.add(live.index);
      }
    }
    const ad_count = Math.ceil(AD_LEN_MS / 2000);
    const ad_base =
      realEntries.find((entry) => entry.start_ms >= AD_AT_MS)?.sequence ??
      fixture.live[0].sequence;
    for (let i = 0; i < ad_count; i++) {
      const start_ms = AD_AT_MS + i * 2000;
      adEntries.push({
        sequence: ad_base + i,
        start_ms,
        duration_ms: Math.min(2000, ad_end_ms - start_ms),
        title: `ad|break|${i}`, // Twitch ad titles contain a literal '|'.
        url: `/ad/${i}.ts`,
        ad: true,
        disc: AD_DISC && i === 0,
      });
    }
    const first_after = realEntries.find((entry) => entry.start_ms >= ad_end_ms);
    if (first_after && AD_DISC) {
      first_after.disc = true;
    }
  }
  markDiscontinuity([...realEntries, ...adEntries]);

  const dvrGroups = buildDvrGroups(fixture);
  const group: Group = {
    fixture,
    initPath,
    eosPath,
    realEntries,
    adEntries,
    adSkipped,
    dvrGroups,
    streamDuration,
    livePath,
    chunkPath,
  };
  for (const live of fixture.live) {
    liveByPath.set(livePath(live), { group, live });
  }
  for (const dvr of dvrGroups) {
    chunkByPath.set(chunkPath(dvr.index), { group, dvr });
  }
  if (initPath) {
    initByPath.set(initPath, group);
  }
  if (eosPath) {
    eosByPath.set(eosPath, group);
  }
  return group;
}

for (const [name, fixture] of Object.entries(fixtures)) {
  groups[name] = makeGroup(name, fixture);
}

function groupForPath(path_name: string): Group | undefined {
  if (!FMP4) {
    return groups.ts;
  }
  return path_name.includes("portrait") ? groups.portrait : groups.landscape;
}
const liveGroupForPath = new Map<string, Group>();
const dvrGroupForPath = new Map<string, Group>();
for (const path_name of LIVE_PATHS) {
  // A fixture set only has the groups that were captured; a path for a group
  // that is not there must 404 rather than quietly serve the other one.
  const group = groupForPath(path_name);
  if (group) liveGroupForPath.set(path_name, group);
}
for (const path_name of DVR_PATHS) {
  const group = groupForPath(path_name);
  if (group) dvrGroupForPath.set(path_name, group);
}

// Ads carry no media of their own: any decodable bytes from the group will do.
const adSource = groups.landscape ?? groups.portrait ?? groups.ts;
if (!adSource) {
  throw new Error("no groups in the fixture manifest");
}
const streamDuration = adSource.streamDuration;

function generateLivePlaylist(
  group: Group,
  spark_time_ms: number,
  origin: string,
): string | undefined {
  const content_now = currentContentMs(spark_time_ms);
  // Only fully produced segments belong in the main live list. The segment
  // currently being written (and the next one) are advertised as prefetches.
  const next_segment_index = group.fixture.live.findIndex(
    (seg) => seg.start_ms + seg.duration_ms > content_now,
  );

  if (next_segment_index === 0) {
    return undefined;
  }

  const available_end =
    next_segment_index === -1 ? group.fixture.live.length : next_segment_index;
  const window_start_ms = Math.max(0, content_now - LIVE_WINDOW_MS);

  let first_sequence = group.fixture.live.findIndex(
    (seg) => seg.start_ms + seg.duration_ms > window_start_ms,
  );
  if (first_sequence < 0 || first_sequence >= available_end) {
    first_sequence = Math.max(0, available_end - 15);
  }

  const available: Entry[] = group.realEntries
    .slice(first_sequence, available_end)
    .filter((entry) => !group.adSkipped.has(entry.live!.index));
  for (const ad of group.adEntries) {
    if (
      ad.start_ms + ad.duration_ms > window_start_ms &&
      ad.start_ms + ad.duration_ms <= content_now
    ) {
      available.push(ad);
    }
  }
  available.sort((a, b) => a.start_ms - b.start_ms);
  if (available.length === 0) {
    return undefined;
  }

  const prefetch = (next_segment_index === -1
    ? []
    : group.fixture.live.slice(next_segment_index, next_segment_index + 2)
  )
    .filter((live) => !group.adSkipped.has(live.index))
    .map(group.livePath);

  const ended = next_segment_index === -1;
  const eos = group.fixture.eos;
  const sequence = available[0].sequence;
  const session_unix = Math.floor(spark_time_ms / 1000);
  const stream_start = iso(spark_time_ms);
  const target_duration = Math.max(
    6,
    Math.ceil(Math.max(...available.map((seg) => seg.duration_ms)) / 1000),
  );
  // Twitch puts EXT-X-MAP before the first media segment; every following
  // fragment is relative to that init. The daemon fetches the URI verbatim, so
  // it has to be absolute, like the segment URLs below.
  const map_line = group.initPath
    ? `\n#EXT-X-MAP:URI="${origin}${group.initPath}"`
    : "";

  let m3u8 = `#EXTM3U
#EXT-X-VERSION:${FMP4 ? 6 : 3}
#EXT-X-TARGETDURATION:${target_duration}
#EXT-X-MEDIA-SEQUENCE:${sequence}
#EXT-X-TWITCH-LIVE-SEQUENCE:${sequence}
#EXT-X-TWITCH-ELAPSED-SECS:${(available[0].start_ms / 1000).toFixed(3)}
#EXT-X-TWITCH-TOTAL-SECS:${((content_now + (ended && eos ? eos.duration_ms : 0)) / 1000).toFixed(3)}
#EXT-X-DATERANGE:ID="playlist-creation-${session_unix}",CLASS="timestamp",START-DATE="${stream_start}",END-ON-NEXT=YES,X-SERVER-TIME="${(spark_time_ms / 1000).toFixed(2)}"
#EXT-X-DATERANGE:ID="playlist-session-${session_unix}",CLASS="twitch-session",START-DATE="${stream_start}",END-ON-NEXT=YES,X-TV-TWITCH-SESSIONID="${session_id}"
#EXT-X-DATERANGE:ID="source-${session_unix}",CLASS="twitch-stream-source",START-DATE="${stream_start}",END-ON-NEXT=YES,X-TV-TWITCH-STREAM-SOURCE="live"
#EXT-X-DATERANGE:ID="trigger-${session_unix}",CLASS="twitch-trigger",START-DATE="${stream_start}",END-ON-NEXT=YES,X-TV-TWITCH-TRIGGER-URL="${origin}/trigger"${map_line}`;

  let position = 0;
  for (const segment of available) {
    // Ads shift the sequence numbers: renumber the emitted window so they
    // stay strictly increasing even though the ad entries have no source
    // sequence of their own.
    segment.sequence = sequence + position++;
    if (segment.disc) {
      m3u8 += "\n#EXT-X-DISCONTINUITY";
    }
    m3u8 += `
#EXT-X-PROGRAM-DATE-TIME:${iso(spark_time_ms + segment.start_ms)}
#EXTINF:${(segment.duration_ms / 1000).toFixed(3)},${segment.title}
${origin}${segment.url}`;
  }

  if (ended) {
    // Twitch closes the playlist with an entry that carries no media at all (an
    // 8-byte `skip` box) and counts its declared second in TOTAL-SECS; the DVR
    // does not have it. Reproducing it is what exercises a recorder's
    // "empty fragment" path.
    if (eos && group.eosPath) {
      m3u8 += `
#EXT-X-PROGRAM-DATE-TIME:${iso(spark_time_ms + eos.start_ms)}
#EXTINF:${(eos.duration_ms / 1000).toFixed(3)},
${origin}${group.eosPath}`;
    }
    m3u8 += `
#EXT-X-ENDLIST
`;
    return m3u8;
  }

  for (const prefetch_url of prefetch) {
    m3u8 += `
#EXT-X-TWITCH-PREFETCH:${origin}${prefetch_url}`;
  }

  return m3u8;
}

function generateDvrPlaylist(
  group: Group,
  spark_time_ms: number,
  origin: string,
): string {
  const content_now = currentContentMs(spark_time_ms);
  // Only advertise groups that have fully landed (plus DVR_LAG_MS of extra
  // simulated publish delay). The in-progress group is the DVR/live edge;
  // that is what gives the DVR playlist its natural ~0-10s lag.
  const available_groups = group.dvrGroups.filter(
    (group) => group.start_ms + group.duration_ms + DVR_LAG_MS <= content_now,
  );
  const target_duration = Math.max(
    12,
    Math.ceil(
      Math.max(0, ...available_groups.map((group) => group.duration_ms)) / 1000,
    ),
  );
  const map_line = group.initPath
    ? `\n#EXT-X-MAP:URI="${origin}${group.initPath}"`
    : "";

  let m3u8 = `#EXTM3U
#EXT-X-VERSION:${FMP4 ? 6 : 3}
#EXT-X-TARGETDURATION:${target_duration}
#ID3-EQUIV-TDTG:${new Date().toISOString().slice(0, 19)}
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-TWITCH-ELAPSED-SECS:0.000
#EXT-X-TWITCH-TOTAL-SECS:${(content_now / 1000).toFixed(3)}
#EXT-X-PROGRAM-DATE-TIME:${iso(spark_time_ms)}${map_line}`;

  for (const dvr of available_groups) {
    if (dvr.disc) {
      m3u8 += "\n#EXT-X-DISCONTINUITY";
    }
    // The header PDT above belongs to the first segment. Twitch repeats PDT
    // for every subsequent segment.
    m3u8 += dvr.index === 0 ? "" : `\n#EXT-X-PROGRAM-DATE-TIME:${iso(spark_time_ms + dvr.start_ms)}`;
    m3u8 += `
#EXTINF:${(dvr.duration_ms / 1000).toFixed(3)},
${origin}${group.chunkPath(dvr.index)}`;
  }

  if (content_now >= group.streamDuration) {
    m3u8 += `
#EXT-X-ENDLIST
`;
  }

  return m3u8;
}

async function dvrBytes(group: DvrGroup): Promise<Buffer> {
  if (group.file) {
    return readFile(path.join(SEGMENTS_DIR, group.file));
  }
  const parts = await Promise.all(
    (group.pieces ?? []).map((piece) => readFile(path.join(SEGMENTS_DIR, piece.file))),
  );
  return Buffer.concat(parts);
}

const TS_PACKET_SIZE = 188;

/**
 * Twitch serves prefetch segments while they are still being produced. The
 * response is chunked and grows over time. This mock does the same: it only
 * publishes the fraction of the file that should exist at the simulated time.
 * Constant bitrate is assumed, so byte position is proportional to time.
 * TS only: an fMP4 fragment is one moof+mdat unit and cannot be cut on a byte
 * boundary, so those are served whole instead.
 */
function streamPrefetchSegment(
  res: ServerResponse,
  bytes: Buffer,
  segment: Live,
  spark_time_ms: number,
): void {
  res.setHeader("content-type", "video/mp2t");
  res.setHeader("cache-control", "no-cache, no-store, private");
  res.setHeader("access-control-allow-origin", "*");
  res.flushHeaders();

  const total = bytes.length;
  const segment_start_ms = spark_time_ms + segment.start_ms;
  let sent = 0;
  let closed = false;

  const timer = setInterval(() => {
    if (closed || res.destroyed) {
      return;
    }

    const sim_now = spark_time_ms + (Date.now() - spark_time_ms) * SPEED;
    const fraction = Math.max(
      0,
      Math.min(1, (sim_now - segment_start_ms) / segment.duration_ms),
    );

    const target =
      fraction >= 1
        ? total
        : Math.min(
            total,
            Math.floor((total * fraction) / TS_PACKET_SIZE) * TS_PACKET_SIZE,
          );

    if (target > sent) {
      res.write(bytes.subarray(sent, target));
      sent = target;
    }

    if (sent >= total) {
      closed = true;
      clearInterval(timer);
      res.end();
    }
  }, 10);

  res.on("close", () => {
    closed = true;
    clearInterval(timer);
  });

  // Do not wait for the first timer tick when the segment is already partly
  // produced.
  const sim_now = spark_time_ms + (Date.now() - spark_time_ms) * SPEED;
  const fraction = Math.max(
    0,
    Math.min(1, (sim_now - segment_start_ms) / segment.duration_ms),
  );
  const target = Math.floor((total * fraction) / TS_PACKET_SIZE) * TS_PACKET_SIZE;
  if (target > 0) {
    res.write(bytes.subarray(0, target));
    sent = target;
  }
}

function playlist(res: ServerResponse, body: string): void {
  res.setHeader("content-type", "application/vnd.apple.mpegurl");
  res.setHeader("cache-control", "no-cache, no-store, private");
  res.setHeader("access-control-allow-origin", "*");
  res.end(body);
}

/**
 * A two-group live master, for exercising dual-format resolution. Twitch uses
 * absolute CDN URLs here; the daemon's live-master parser also ignores lines
 * that do not start with `http`, so relative paths would drop both variants.
 */
/**
 * The multivariant playlist, built from the groups this fixture set actually
 * has: a set captured from one variant is a one-entry master, not a two-entry
 * one that points at a 404. The attributes come from the capture's own master
 * when it had one.
 */
function masterPlaylist(origin: string): string {
  let body = "#EXTM3U\n#EXT-X-VERSION:6\n";
  for (const [name, group] of Object.entries(groups)) {
    const portrait = name === "portrait";
    const streamInf =
      group.fixture.streamInf ??
      (portrait
        ? 'BANDWIDTH=8000000,RESOLUTION=1080x1920,STABLE-VARIANT-ID="1080p60-portrait",IVS-NAME="1080p60",IVS-GROUPS="portrait",IVS-VARIANT-SOURCE="source"'
        : 'BANDWIDTH=8000000,RESOLUTION=1920x1080,STABLE-VARIANT-ID="chunked",IVS-NAME="1080p60",IVS-GROUPS="landscape",IVS-VARIANT-SOURCE="source"');
    const livePath = !FMP4
      ? "/index.m3u8"
      : portrait
        ? "/portrait.m3u8"
        : "/index.m3u8";
    body += `#EXT-X-STREAM-INF:${streamInf}\n${origin}${livePath}\n`;
  }
  return body;
}

function segment(res: ServerResponse, bytes: Buffer): void {
  res.setHeader("content-type", FMP4 ? "video/mp4" : "video/mp2t");
  res.setHeader("access-control-allow-origin", "*");
  res.end(bytes);
}

function notFound(res: ServerResponse): void {
  res.statusCode = 404;
  res.end("dummy");
}

const spark_time_ms = Date.now() - START_MS / SPEED;

/** The channel(s) the fixtures belong to. `MOCK_CHANNELS="login:id,..."`
 * serves several channels over the one fixture set (every channel's
 * pipeline fetches the same segment paths; only the GQL identity
 * differs) for multi-stream load tests; unset keeps the legacy
 * single-channel `MOCK_LOGIN`/`MOCK_CHANNEL_ID`. */
const MOCK_LOGIN = process.env.MOCK_LOGIN ?? "sunnys";
const MOCK_CHANNEL_ID = process.env.MOCK_CHANNEL_ID ?? "7";
const MOCK_BROADCAST_ID = "42";
interface MockChannel {
  login: string;
  id: string;
  broadcastId: string;
}
const MOCK_USERS: MockChannel[] = (process.env.MOCK_CHANNELS ?? "")
  .split(",")
  .map((entry) => entry.trim())
  .filter(Boolean)
  .map((entry, i) => {
    const [login, id] = entry.split(":");
    return {
      login: (login ?? "").toLowerCase(),
      id: id || String(9101 + i),
      broadcastId: String(42 + i),
    };
  });
if (MOCK_USERS.length === 0) {
  MOCK_USERS.push({
    login: MOCK_LOGIN.toLowerCase(),
    id: MOCK_CHANNEL_ID,
    broadcastId: MOCK_BROADCAST_ID,
  });
}
const MOCK_PRIMARY = MOCK_USERS[0];
/** A 1x1 transparent PNG, so the avatar fetch is not a 404 storm. */
const AVATAR = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
  "base64",
);

async function readBody(req: import("node:http").IncomingMessage): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(Buffer.from(chunk));
  return Buffer.concat(chunks).toString("utf8");
}

/** The GQL shape `gql.rs` and `variant.rs` parse, for one mock channel. */
function mockUserFor(channel: MockChannel, origin: string) {
  return {
    id: channel.id,
    login: channel.login,
    chatColor: "#009146",
    displayName:
      channel === MOCK_PRIMARY && MOCK_USERS.length === 1
        ? "Sunnys 🌈"
        : channel.login,
    profileImageURL: `${origin}/avatar.png`,
    broadcastSettings: {
      title: "🎉 mock broadcast 🔥 ✨",
      game: { id: "1", name: "Mock", displayName: "Mock" },
    },
    stream: {
      id: channel.broadcastId,
      createdAt: new Date(Date.now() - 60_000).toISOString(),
      viewersCount: 1,
      collaborationViewersCount: 0,
    },
    lastBroadcast: null,
  };
}

function mockUser(origin: string) {
  return mockUserFor(MOCK_PRIMARY, origin);
}

/** TV device-flow login, modeled for the offline dev loop. The mode picks
 * the token endpoint's answer: `approve` (default) pends twice then issues
 * tokens, `deny`/`expire` fail the attempt, `pending` never approves. */
const MOCK_DEVICE_MODE = process.env.MOCK_DEVICE_MODE ?? "approve";
let devicePolls = 0;

function oauthJson(res: import("node:http").ServerResponse, status: number, body: unknown) {
  res.statusCode = status;
  res.setHeader("content-type", "application/json");
  res.end(JSON.stringify(body));
}

function oauthDevice(res: import("node:http").ServerResponse, origin: string) {
  devicePolls = 0;
  oauthJson(res, 200, {
    device_code: "mock-device-code",
    user_code: "ABCDEF",
    verification_uri: `${origin}/activate`,
    expires_in: 600,
    interval: 1,
  });
}

function oauthToken(res: import("node:http").ServerResponse, body: string) {
  const params = new URLSearchParams(body);
  const grant = params.get("grant_type");
  if (grant === "refresh_token") {
    if (params.get("refresh_token") === "mock-tv-refresh") {
      oauthJson(res, 200, {
        access_token: "mock-tv-access",
        refresh_token: "mock-tv-refresh",
        expires_in: 3600,
        token_type: "bearer",
      });
    } else {
      oauthJson(res, 400, { error: "invalid_grant", message: "Invalid refresh token" });
    }
    return;
  }
  if (grant !== "urn:ietf:params:oauth:grant-type:device_code") {
    oauthJson(res, 400, { error: "invalid_grant", message: "unsupported grant_type" });
    return;
  }
  devicePolls += 1;
  if (MOCK_DEVICE_MODE === "deny") {
    oauthJson(res, 400, { error: "access_denied", message: "the user declined" });
  } else if (MOCK_DEVICE_MODE === "expire") {
    oauthJson(res, 400, { error: "expired_token", message: "the device code expired" });
  } else if (MOCK_DEVICE_MODE === "pending" || devicePolls <= 2) {
    oauthJson(res, 400, { error: "authorization_pending", message: "not yet authorized" });
  } else {
    oauthJson(res, 200, {
      access_token: "mock-tv-access",
      refresh_token: "mock-tv-refresh",
      expires_in: 3600,
      token_type: "bearer",
    });
  }
}

function oauthValidate(req: import("node:http").IncomingMessage, res: import("node:http").ServerResponse) {
  if (req.headers.authorization === "OAuth mock-tv-access") {
    oauthJson(res, 200, {
      client_id: "ue6666qo983tsx6so1t0vnawi233wa",
      login: "mockuser",
      user_id: "424242",
      expires_in: 3600,
      scopes: ["channel_read", "chat:read", "user_read"],
    });
  } else {
    oauthJson(res, 401, { status: 401, message: "invalid access token" });
  }
}

/** Mock points ledger: SendEvents heartbeats credit +10 each, a streak
 * counts at 4 events on the mock channel, the bonus chest opens at 3
 * events and pays +50 once. Deliberately simpler than Twitch's slot
 * gate — the mock proves the daemon's loop, not Twitch's rules. */
let mockBalance = 1000;
let mockClaimed = false;
const minuteWatchedByChannel = new Map<string, number>();

function totalMinuteWatched(): number {
  let total = 0;
  for (const count of minuteWatchedByChannel.values()) total += count;
  return total;
}

function mockStreakRow(counted: boolean) {
  return {
    channel: {
      id: MOCK_CHANNEL_ID,
      owner: { login: MOCK_LOGIN },
      stream: { id: MOCK_BROADCAST_ID, createdAt: new Date(Date.now() - 60_000).toISOString() },
    },
    value: counted ? 1 : 0,
    achievedAt: counted ? new Date().toISOString() : null,
    isSuspended: false,
    state: "ACTIVE",
    expiresAt: null,
  };
}

function creditSendEvents(variables: any): void {
  try {
    const data = String(variables?.input?.data ?? "");
    const events = JSON.parse(gunzipSync(Buffer.from(data, "base64")).toString("utf8")) as any[];
    for (const entry of events) {
      const props = entry?.properties ?? {};
      const channelId = String(props.channel_id ?? "");
      minuteWatchedByChannel.set(channelId, (minuteWatchedByChannel.get(channelId) ?? 0) + 1);
      mockBalance += 10;
      console.log(`points: minute-watched ${props.channel} (+10 -> ${mockBalance})`);
      notifyPointsEarned("424242", {
        type: "points-earned",
        reason: "WATCH",
        channel_id: Number(channelId) || channelId,
        balance: mockBalance,
      });
    }
  } catch (error) {
    console.log(`points: undecodable SendEvents payload: ${String(error)}`);
  }
}

function gqlResponse(operation: string | undefined, variables: any, origin: string) {
  switch (operation) {
    case "UserByLogin": {
      const wanted = String(variables?.login ?? "").toLowerCase();
      const channel = MOCK_USERS.find((c) => c.login === wanted);
      if (!channel) return { data: { user: null } };
      return { data: { user: mockUserFor(channel, origin) } };
    }
    case "UsersByIds": {
      const ids = (variables?.ids ?? []) as string[];
      const account = {
        ...mockUser(origin),
        id: "424242",
        login: "mockuser",
        displayName: "Mock User",
      };
      return {
        data: {
          users: ids.map((id) => {
            if (String(id) === "424242") return account;
            const channel = MOCK_USERS.find((c) => c.id === String(id));
            return channel ? mockUserFor(channel, origin) : null;
          }),
        },
      };
    }
    case "SendEvents": {
      creditSendEvents(variables);
      return { data: { sendSpadeEvents: { statusCode: 204 } } };
    }
    case "BatchGetWatchStreaks": {
      const counted = (minuteWatchedByChannel.get(MOCK_CHANNEL_ID) ?? 0) >= 4;
      const row = mockStreakRow(counted);
      const rows = variables?.filter === "NEEDS_PROGRESS" ? (counted ? [] : [row]) : [row];
      return { data: { batchGetWatchStreaks: rows } };
    }
    case "ChannelPointsContext": {
      const availableClaim =
        !mockClaimed && totalMinuteWatched() >= 3 ? { id: "mock-claim-1" } : null;
      return {
        data: {
          community: {
            channel: {
              self: { communityPoints: { balance: mockBalance, availableClaim } },
            },
          },
        },
      };
    }
    case "ClaimCommunityPoints": {
      if (mockClaimed) {
        return {
          data: {
            claimCommunityPoints: {
              claim: null,
              currentPoints: mockBalance,
              error: { code: "ALREADY_CLAIMED" },
            },
          },
        };
      }
      mockClaimed = true;
      mockBalance += 50;
      return {
        data: {
          claimCommunityPoints: {
            claim: { id: "mock-claim-1", pointsEarnedTotal: 50 },
            currentPoints: mockBalance,
            error: null,
          },
        },
      };
    }
    case "PlaybackAccessToken":
      return {
        data: {
          streamPlaybackAccessToken: {
            value: JSON.stringify({ channel: MOCK_LOGIN }),
            signature: "mock",
          },
        },
      };
    // The archive routes are not modeled; the recorder promotes live.
    default:
      return { data: null };
  }
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url ?? "/", `http://${req.headers.host ?? "localhost"}`);
  const origin = `http://${url.host}`;

  try {
    if (url.pathname === "/master.m3u8") {
      playlist(res, masterPlaylist(origin));
      return;
    }

    // TV device-flow login for the daemon's `--debug` enrollment loop.
    if (req.method === "POST" && url.pathname === "/oauth2/device") {
      oauthDevice(res, origin);
      return;
    }
    if (req.method === "POST" && url.pathname === "/oauth2/token") {
      oauthToken(res, await readBody(req));
      return;
    }
    if (url.pathname === "/oauth2/validate") {
      oauthValidate(req, res);
      return;
    }

    // The daemon posts its GQL here when `--debug` points the edge at the mock.
    if (req.method === "POST" && url.pathname === "/gql") {
      const body = await readBody(req);
      const request = JSON.parse(body) as { operationName?: string; variables?: unknown };
      res.setHeader("content-type", "application/json");
      res.end(JSON.stringify(gqlResponse(request.operationName, request.variables, origin)));
      return;
    }

    // Usher: `<base>/api/v2/channel/hls/<login>.m3u8` answers the master.
    if (url.pathname.startsWith("/api/v2/channel/hls/")) {
      playlist(res, masterPlaylist(origin));
      return;
    }

    if (url.pathname === "/avatar.png") {
      res.setHeader("content-type", "image/png");
      res.end(AVATAR);
      return;
    }

    const live_group = liveGroupForPath.get(url.pathname);
    if (live_group) {
      const body = generateLivePlaylist(live_group, spark_time_ms, origin);
      if (body === undefined) {
        notFound(res);
        return;
      }
      playlist(res, body);
      return;
    }

    const dvr_group = dvrGroupForPath.get(url.pathname);
    if (dvr_group) {
      playlist(res, generateDvrPlaylist(dvr_group, spark_time_ms, origin));
      return;
    }

    const init_group = initByPath.get(url.pathname);
    if (init_group) {
      segment(res, await readFile(path.join(SEGMENTS_DIR, init_group.fixture.init!)));
      return;
    }

    const eos_group = eosByPath.get(url.pathname);
    if (eos_group?.fixture.eos) {
      segment(res, await readFile(path.join(SEGMENTS_DIR, eos_group.fixture.eos.file)));
      return;
    }

    const chunk = chunkByPath.get(url.pathname);
    if (chunk) {
      if (
        DVR_403_BEFORE_MS !== undefined &&
        chunk.dvr.start_ms < DVR_403_BEFORE_MS
      ) {
        res.statusCode = 403;
        res.end("forbidden");
        return;
      }

      const bytes = await dvrBytes(chunk.dvr);
      console.log(
        `${url.pathname} ${chunk.dvr.file ?? `${chunk.dvr.pieces?.length} live pieces`}`,
      );
      console.log(xxh3.xxh128(bytes).toString(16).padStart(32, "0"));
      segment(res, bytes);
      return;
    }

    if (/^\/ad\/\d+\.ts$/.test(url.pathname)) {
      const bytes = await readFile(
        path.join(SEGMENTS_DIR, adSource.fixture.live[0].file),
      );
      segment(res, bytes);
      return;
    }

    const live = liveByPath.get(url.pathname);
    if (live) {
      const bytes = await readFile(path.join(SEGMENTS_DIR, live.live.file));
      const content_now = currentContentMs(spark_time_ms);
      console.log(url.pathname);
      console.log(xxh3.xxh128(bytes).toString(16).padStart(32, "0"));

      if (segmentComplete(live.live, content_now)) {
        segment(res, bytes);
      } else {
        const produced = Math.max(
          0,
          Math.min(
            100,
            ((content_now - live.live.start_ms) / live.live.duration_ms) * 100,
          ),
        );
        console.log(
          `prefetch ${live.live.file} (${produced.toFixed(1)}% produced)` +
            (FMP4 ? " — sending whole fragment" : ""),
        );
        if (FMP4) {
          segment(res, bytes);
        } else {
          streamPrefetchSegment(res, bytes, live.live, spark_time_ms);
        }
      }
      return;
    }

    notFound(res);
  } catch (error) {
    console.error(error);
    if (!res.headersSent) {
      res.statusCode = 500;
    }
    res.end("error");
  }
});

server.listen(8000, () => {
  console.log(
    `mock server listening on http://127.0.0.1:8000 (${FMP4 ? "fMP4" : "TS"} fixtures, ` +
      `speed ${SPEED}x, start ${START_MS} ms in, ` +
      `${adSource.fixture.live.length} live segments, ${adSource.dvrGroups.length} DVR groups)`,
  );
  console.log(
    `knobs: ad=${AD_AT_MS ?? "off"}+${AD_LEN_MS} disc=${AD_DISC} ` +
      `dvr403=${DVR_403_BEFORE_MS ?? "off"} disc-at=${DISC_AT_MS ?? "off"} ` +
      `chunk-segs=${CHUNK_SEGS || "captured"} window=${LIVE_WINDOW_MS}`,
  );
});

startHermes(() => currentContentMs(spark_time_ms) >= streamDuration);
// The IRC mock on :8002 — the daemon reaches it with SIPHON_CHAT_URL.
startChat();
