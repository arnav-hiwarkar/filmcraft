#!/usr/bin/env python3
"""Compare decoded click peaks to their expected output samples.

Usage: analyse.py <m10 dir> <out dir>
Each case must hear every click on both channels in both variants and all three
decoders. Every with-roll offset, left and right, must be zero. Both Linux runs must pass and produce
identical exports and offsets. No-roll offsets show whether the group changed
AVFoundation timing. Writes a JSON result and a Markdown summary.
"""
import array
import hashlib
import json
import math
import os
import sys
from pathlib import Path

from prepare import CASES, RUNS, VARIANTS

REACH = 2_400
# Source clicks are 0.9; lower decoded peaks can be background or AAC ringing.
MIN_CLICK = 0.2
AVF_DECODERS = ("avf-track", "avf-mix")
DECODERS = ("ffmpeg", *AVF_DECODERS)


def load(path, shift):
    a = array.array("f")
    raw = path.read_bytes()
    if len(raw) % 8:
        raise ValueError("PCM does not contain whole stereo float32 frames")
    a.frombytes(raw)
    if sys.byteorder != "little":
        a.byteswap()
    if shift > 0:
        a = array.array("f", [0.0]) * (2 * shift) + a
    elif shift < 0:
        a = a[-2 * shift:]
    return a


def peak(stereo, around, channel):
    """Find the loudest frame of one channel (0 left, 1 right) in the click's window."""
    window = range(max(0, around - REACH), min(len(stereo) // 2, around + REACH))
    best = max(window, key=lambda i: abs(stereo[2 * i + channel]), default=None)
    if best is None:
        return None
    level = abs(stereo[2 * best + channel])
    return best if math.isfinite(level) and level >= MIN_CLICK else None


def read_json(path, default=None):
    try:
        return json.loads(path.read_text())
    except (FileNotFoundError, json.JSONDecodeError):
        return default


def test_exits(root):
    path = root / "test-exit.txt"
    exits = {}
    if path.is_file():
        for line in path.read_text().splitlines():
            fields = line.split()
            if len(fields) == 2:
                run, code = fields
                exits[run] = code if run not in exits else "duplicate"
    return exits


def analyse_case(directory, case, ext):
    filename = f"export.{ext}"
    source = directory / filename
    exp = read_json(directory / "expected.json", {})
    clicks = exp.get("clicks") if isinstance(exp, dict) else None
    fixture_ok = (isinstance(clicks, list) and bool(clicks)
                  and all(type(c) is int and c >= REACH for c in clicks)
                  and clicks == sorted(set(clicks))
                  and (exp.get("case"), exp.get("file"), exp.get("rate")) == (case, filename, 48_000))
    starts = read_json(directory / "ffmpeg-start-frames.json", {})
    row = {
        "expected": exp,
        "export_sha256": hashlib.sha256(source.read_bytes()).hexdigest() if source.is_file() else None,
        "ffmpeg_start_frames": starts,
        "avf_stats": {v: read_json(directory / f"{v}.avf-stats.json") for v in VARIANTS},
        "offsets": {},
        "issues": [],
    }
    if not fixture_ok:
        row["issues"].append("missing or invalid fixture metadata")
    if row["export_sha256"] is None:
        row["issues"].append(f"missing {filename}")
    for variant in VARIANTS:
        for decoder in DECODERS:
            key = f"{variant}/{decoder}"
            path = directory / f"{variant}.{decoder}.f32"
            row["offsets"][key] = None
            shift = starts.get(variant) if isinstance(starts, dict) else None
            if decoder != "ffmpeg":
                shift = 0
            if not fixture_ok:
                continue
            if not path.is_file() or type(shift) is not int:
                row["issues"].append(f"{key}: missing PCM or verified timing")
                continue
            try:
                pcm = load(path, shift)
            except ValueError as err:
                row["issues"].append(f"{key}: {err}")
                continue
            # each channel on its own: a click delayed or missing on one side fails
            peaks = [[peak(pcm, click, ch) for click in clicks] for ch in (0, 1)]
            if any(None in side or len(set(side)) != len(clicks) for side in peaks):
                row["issues"].append(f"{key}: did not hear every click on both channels")
                continue
            # a decoder may shift the whole stream (the no-roll control), never one channel
            if peaks[0] != peaks[1]:
                row["issues"].append(f"{key}: left and right hear a click on different samples")
                continue
            # flat, per click: left offset then right offset
            row["offsets"][key] = [p - c for pl, pr, c in zip(*peaks, clicks) for p in (pl, pr)]
    return row


def case_verdict(rows, tests_ok):
    complete = all(not row["issues"] for row in rows)
    same_bytes = complete and len({row["export_sha256"] for row in rows}) == 1
    same_offsets = complete and all(row["offsets"] == rows[0]["offsets"] for row in rows)
    same_expected = complete and all(row["expected"] == rows[0]["expected"] for row in rows)

    def aligned(variant, decoders):
        return complete and all(
            not any(row["offsets"][f"{variant}/{decoder}"])
            for row in rows for decoder in decoders
        )

    roll_aligned = aligned("roll", DECODERS)
    return {
        "positive": tests_ok and roll_aligned and same_bytes and same_offsets and same_expected,
        "complete": complete,
        "with_roll_all_decoders_on_source": roll_aligned,
        "without_roll_ffmpeg_on_source": aligned("noroll", ("ffmpeg",)),
        "without_roll_avf_on_source": aligned("noroll", AVF_DECODERS),
        "roll_changes_avf": complete and any(
            row["offsets"][f"noroll/{d}"] != row["offsets"][f"roll/{d}"]
            for row in rows for d in AVF_DECODERS
        ),
        "runs_byte_identical": same_bytes,
        "runs_same_offsets": same_offsets,
        "runs_same_expected": same_expected,
    }


def main():
    root, out = Path(sys.argv[1]), Path(sys.argv[2])
    out.mkdir(parents=True, exist_ok=True)
    exits = test_exits(root)
    tests_ok = all(exits.get(run) == "0" for run in RUNS)
    runs = {run: {case: analyse_case(root / run / case, case, ext) for case, ext in CASES.items()}
            for run in RUNS}
    cases = {case: case_verdict([runs[run][case] for run in RUNS], tests_ok) for case in CASES}
    positive = all(verdict["positive"] for verdict in cases.values())
    versions = root / "linux-versions.txt"
    result = {
        "cell": "M10", "label": "M", "metric": "decoded click peak minus expected output sample, per click left then right",
        "sha": os.environ.get("M10_SHA", ""), "base_sha": os.environ.get("M10_BASE_SHA", ""),
        "linux": versions.read_text() if versions.is_file() else "",
        "macos": os.environ.get("M10_MACOS", ""), "test_exits": exits,
        "verdict": {"positive": positive, "linux_tests_passed": tests_ok},
        "cases": cases, "runs": runs,
    }
    (out / "m10-result.json").write_text(json.dumps(result, indent=1) + "\n")

    lines = ["# M10 FilmCraft AAC click offsets (M, samples at 48 kHz)", "",
             f"Head `{result['sha']}` · base `{result['base_sha']}` · macOS `{result['macos']}` · Linux tests {exits}",
             "", "Offsets are relative to the expected output sample, per click left then right. Missing results are shown as —.",
             "", "| Case | Run | Variant | ffmpeg | AVF track | AVF mix |",
             "|---|---|---|---|---|---|"]
    for case in CASES:
        for run in RUNS:
            offsets = runs[run][case]["offsets"]
            for variant in VARIANTS:
                values = [offsets[f"{variant}/{d}"] for d in DECODERS]
                cells = " | ".join("—" if v is None else str(v) for v in values)
                lines.append(f"| {case} | {run} | {variant} | {cells} |")
    lines += ["", f"Overall verdict **{'PASS' if positive else 'FAIL'}**.", ""]
    for case, verdict in cases.items():
        lines.append(f"- **{case}** " + ", ".join(f"`{key}={value}`" for key, value in verdict.items()))
        for run in RUNS:
            for issue in runs[run][case]["issues"]:
                lines.append(f"  - {run} {issue}")
    (out / "m10-result.md").write_text("\n".join(lines) + "\n")
    print("\n".join(lines))
    sys.exit(0 if positive else 1)


if __name__ == "__main__":
    main()
