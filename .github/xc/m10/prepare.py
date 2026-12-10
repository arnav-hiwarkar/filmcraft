#!/usr/bin/env python3
"""Make roll and no-roll variants and decode them with the ffmpeg CI oracle.

Usage: prepare.py <m10 dir>
Each run1/ or run2/ case has export.mp4 or export.m4a and expected.json.
Write roll.<ext>, noroll.<ext>, stereo 48 kHz float32 PCM for each, and the
oracle's stream start frames for placement on the export timeline.
"""
from fractions import Fraction
import json
import struct
import subprocess
import sys
from pathlib import Path

CASES = {"movie": "mp4", "movie-trim": "mp4", "m4a": "m4a", "m4a-trim": "m4a"}
RUNS = ("run1", "run2")
VARIANTS = ("noroll", "roll")
CONTAINERS = {b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts", b"dinf"}


def boxes(buf, start, end):
    """(type, start, header, size) for each box in buf[start:end]."""
    out = []
    o = start
    while o + 8 <= end:
        size, kind = struct.unpack(">I4s", buf[o:o + 8])
        header = 8
        if size == 1:
            size = struct.unpack(">Q", buf[o + 8:o + 16])[0]
            header = 16
        elif size == 0:
            size = end - o
        assert size >= header and o + size <= end, f"bad box {kind} at {o}"
        out.append((kind, o, header, size))
        o += size
    return out


def find(buf, start, end, kind):
    return [b for b in boxes(buf, start, end) if b[0] == kind]


def audio_trak(buf, moov):
    _, o, h, s = moov
    for trak in find(buf, o + h, o + s, b"trak"):
        _, to, th, ts = trak
        mdia = find(buf, to + th, to + ts, b"mdia")[0]
        _, mo, mh, ms = mdia
        hdlr = find(buf, mo + mh, mo + ms, b"hdlr")[0]
        if buf[hdlr[1] + hdlr[2] + 8:hdlr[1] + hdlr[2] + 12] == b"soun":
            minf = find(buf, mo + mh, mo + ms, b"minf")[0]
            stbl = find(buf, minf[1] + minf[2], minf[1] + minf[3], b"stbl")[0]
            return [trak, mdia, minf, stbl]
    raise SystemExit("no audio track")


def roll_boxes(buf, stbl):
    _, o, h, s = stbl
    return [b for b in boxes(buf, o + h, o + s) if b[0] in (b"sgpd", b"sbgp") and buf[b[1] + b[2] + 4:b[1] + b[2] + 8] == b"roll"]


def without_roll(buf):
    buf = bytearray(buf)
    moov = find(buf, 0, len(buf), b"moov")[0]
    for _, o, _, _ in roll_boxes(buf, audio_trak(buf, moov)[3]):
        buf[o + 4:o + 8] = b"free"
    return bytes(buf)


def with_roll(buf):
    moov = find(buf, 0, len(buf), b"moov")[0]
    path = audio_trak(buf, moov)
    stbl = path[3]
    if roll_boxes(buf, stbl):
        return buf
    _, so, sh, ss = stbl
    stsz = find(buf, so + sh, so + ss, b"stsz")[0]
    count = struct.unpack(">I", buf[stsz[1] + stsz[2] + 8:stsz[1] + stsz[2] + 12])[0]
    add = (struct.pack(">I4sI4sIIh", 26, b"sgpd", 1 << 24, b"roll", 2, 1, -1)
           + struct.pack(">I4sI4sIII", 28, b"sbgp", 0, b"roll", 1, count, 1))
    assert len(add) == 54
    out = bytearray(buf)
    insert_at = so + ss
    # Grow every box on the path (moov ... stbl); only 32-bit sizes appear in these exports.
    for _, o, h, _ in [moov] + path:
        assert h == 8, "64-bit box size"
        size = struct.unpack(">I", out[o:o + 4])[0]
        out[o:o + 4] = struct.pack(">I", size + len(add))
    out[insert_at:insert_at] = add
    # Chunk offsets past the insertion point move with it (moov before mdat).
    if any(mdat[1] >= insert_at for mdat in find(buf, 0, len(buf), b"mdat")):
        moov2 = find(out, 0, len(out), b"moov")[0]
        for trak in find(out, moov2[1] + 8, moov2[1] + moov2[3], b"trak"):
            stack = [trak]
            while stack:
                kind, o, h, s = stack.pop()
                if kind in CONTAINERS:
                    stack += boxes(out, o + h, o + s)
                elif kind in (b"stco", b"co64"):
                    n = struct.unpack(">I", out[o + h + 4:o + h + 8])[0]
                    w = 4 if kind == b"stco" else 8
                    fmt = ">I" if w == 4 else ">Q"
                    for i in range(n):
                        p = o + h + 8 + i * w
                        offset = struct.unpack(fmt, out[p:p + w])[0]
                        if offset >= insert_at:
                            out[p:p + w] = struct.pack(fmt, offset + len(add))
    return bytes(out)


def ffmpeg_decode(src, dst):
    with open(dst, "wb") as f:
        subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-xerror", "-i", str(src), "-map", "0:a:0",
                        "-f", "f32le", "-ac", "2", "-ar", "48000", "-"], stdout=f, check=True)


def ffmpeg_start_frames(src):
    """Verify the stream start against the first decoded audio frame."""
    probe = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "a:0", "-show_frames",
         "-show_entries", "stream=start_pts,time_base:frame=best_effort_timestamp",
         "-of", "json", str(src)],
        capture_output=True, text=True, check=True,
    )
    info = json.loads(probe.stdout)
    try:
        stream = info["streams"][0]
        start = stream["start_pts"]
        first = info["frames"][0]["best_effort_timestamp"]
        if int(start) == int(first):
            return round(int(start) * Fraction(stream["time_base"]) * 48_000)
    except (KeyError, IndexError, ValueError, ZeroDivisionError):
        pass
    return None


def main():
    root = Path(sys.argv[1])
    for run in RUNS:
        for case, ext in CASES.items():
            directory = root / run / case
            if not (directory / "expected.json").is_file():
                raise SystemExit(f"missing fixture metadata: {directory / 'expected.json'}")
            src = (directory / f"export.{ext}").read_bytes()
            (directory / f"roll.{ext}").write_bytes(with_roll(src))
            (directory / f"noroll.{ext}").write_bytes(without_roll(src))
            starts = {}
            for variant in VARIANTS:
                path = directory / f"{variant}.{ext}"
                ffmpeg_decode(path, directory / f"{variant}.ffmpeg.f32")
                starts[variant] = ffmpeg_start_frames(path)
            (directory / "ffmpeg-start-frames.json").write_text(json.dumps(starts) + "\n")
            print(run, case, "ffmpeg start frames", starts)


if __name__ == "__main__":
    main()
