#!/usr/bin/env python3
"""Verify one disk recording's v4 index (format: crates/daemon/src/index.hexpat).

Usage: check-recording-index.py <index-file> [--expect-start-ms N] [--min-span-ms N]

Exits 0 when the index parses, its segment records start at (or before) the
expected broadcast-relative elapsed time, form a contiguous timeline (a gap is
allowed only where a Discontinuity record sits), and cover at least the
expected span. Prints one summary line; failures go to stderr. Stdlib only.
"""

import argparse
import struct
import sys

HEADER = struct.Struct("<8sIQ")
SEGMENT_HEAD = struct.Struct("<BQIQIQI")  # + u128 hash + u8 flags = 54 bytes


def fail(message: str) -> int:
    print(f"check-recording-index: {message}", file=sys.stderr)
    return 1


def parse(data: bytes):
    if len(data) < HEADER.size:
        raise ValueError("index shorter than its header")
    magic, version, broadcast_id = HEADER.unpack_from(data, 0)
    if magic != b"OZENIKEN" or version != 4:
        raise ValueError(f"bad header: magic={magic!r} version={version}")

    segments = []  # (source, sequence, elapsed_ms, duration_ms, byte_length, after_discontinuity)
    counts = {"init": 0, "discontinuity": 0, "run": 0}
    after_discontinuity = False
    offset = HEADER.size
    while offset < len(data):
        kind = data[offset]
        offset += 1
        if kind == 0:  # Segment
            source, sequence, elapsed, _pdt, duration, _off, length = SEGMENT_HEAD.unpack_from(data, offset)
            offset += 54
            segments.append((source, sequence, elapsed, duration, length, after_discontinuity))
            after_discontinuity = False
        elif kind == 1:  # Init
            offset += 37
            counts["init"] += 1
        elif kind == 2:  # Discontinuity
            offset += 8
            counts["discontinuity"] += 1
            after_discontinuity = True
        elif kind == 3:  # Run
            offset += 41
            counts["run"] += 1
        else:
            raise ValueError(f"unknown record type {kind} at {offset - 1}")
    return broadcast_id, segments, counts


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("index", help="path to a recording's index file")
    parser.add_argument("--expect-start-ms", type=int, default=0,
                        help="first segment must start at or before this elapsed ms (default 0)")
    parser.add_argument("--min-span-ms", type=int, default=0,
                        help="recorded span must cover at least this many ms (default 0)")
    args = parser.parse_args()

    with open(args.index, "rb") as fh:
        data = fh.read()
    try:
        broadcast_id, segments, counts = parse(data)
    except (ValueError, struct.error) as error:
        return fail(str(error))
    if not segments:
        return fail("index has no segments")

    holes = []
    for prev, cur in zip(segments, segments[1:]):
        expected = prev[2] + prev[3]
        if cur[2] != expected and not cur[5]:
            holes.append((cur[2] / 1000, (cur[2] - expected) / 1000))

    span_ms = sum(seg[3] for seg in segments)
    live = sum(1 for seg in segments if seg[0] == 0)
    dvr = sum(1 for seg in segments if seg[0] == 1)
    print(
        f"broadcast={broadcast_id} segments={len(segments)} (live={live} dvr={dvr}) "
        f"span={span_ms / 1000:.1f}s start_elapsed={segments[0][2] / 1000:.1f}s "
        f"holes={len(holes)} {counts}"
    )

    if segments[0][2] > args.expect_start_ms:
        return fail(
            f"first segment starts at {segments[0][2]}ms, expected <= {args.expect_start_ms}ms "
            "(the head of the broadcast was never backfilled)"
        )
    if holes:
        return fail(f"{len(holes)} timeline hole(s), first at {holes[0][0]:.1f}s ({holes[0][1]:.1f}s wide)")
    if span_ms < args.min_span_ms:
        return fail(f"span {span_ms}ms < required {args.min_span_ms}ms")
    return 0


if __name__ == "__main__":
    sys.exit(main())
