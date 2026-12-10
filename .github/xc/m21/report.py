"""Combine three M21 measurements into one Markdown artifact with JSON evidence."""

import json
from pathlib import Path
import sys


def gate(first, repeat):
    def counts(run):
        return [
            (row["edit"], row["affected_frames"], row["counts"]) for row in run["rows"]
        ]

    failures = []
    if first["inputs"] != repeat["inputs"] or counts(first) != counts(repeat):
        failures.append("Head runs disagree on inputs, edit ranges or counts.")
    for label, run in [("head 1", first), ("head 2", repeat)]:
        for row in run["rows"]:
            edit = row["edit"]
            count = row["counts"]
            if count["dirty_minimum"] <= 2 and count["rekeyed"] > 2:
                failures.append(
                    f"{label}, {edit}: re-keyed {count['rekeyed']} windows "
                    f"for a dirty minimum of {count['dirty_minimum']}."
                )
            ms = row["ms_per_segment"]
            if ms > 1:
                failures.append(f"{label}, {edit}: {ms:.3f} ms/window exceeds 1 ms.")
    return failures


def table(runs, failures):
    lines = [
        "## M21 · FilmCraft preview key cost and invalidation",
        "",
        "M = measured on the runner. I = derived from the edit's affected frame range.",
        "Dirty minimum counts affected segments on the original grid and uses the new grid",
        "for added frames past the original end. Segment sizes differ between key schemes.",
        "",
        "| Run | Edit | Segments (M) | Re-keyed (M) | Re-keyed frames (M) | Dirty minimum (I) | Median ms (M) | ms/segment (M) |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
    ]
    for label, run in runs.items():
        for row in run["rows"]:
            c = row["counts"]
            lines.append(
                f"| {label} | {row['edit']} | {c['segments']} | {c['rekeyed']} | "
                f"{c['rekeyed_frames']} | {c['dirty_minimum']} | {row['median_ms']:.3f} | "
                f"{row['ms_per_segment']:.3f} |"
            )

    lines.extend(["", "**Gate failed**" if failures else "**Gate passed**", ""])
    lines.extend(f"- {failure}" for failure in failures)
    return "\n".join(lines) + "\n"


def main():
    head, base, repeat, output, summary = map(Path, sys.argv[1:])
    runs = {
        label: json.loads(path.read_text(encoding="utf-8"))
        for label, path in [("head 1", head), ("whole clip", base), ("head 2", repeat)]
    }
    failures = gate(runs["head 1"], runs["head 2"])
    rendered = table(runs, failures)
    evidence = json.dumps({"runs": runs, "gate_failures": failures}, indent=2)
    output.write_text(f"{rendered}\n```json\n{evidence}\n```\n", encoding="utf-8")
    with summary.open("a", encoding="utf-8") as step_summary:
        step_summary.write(rendered)
    return int(bool(failures))


if __name__ == "__main__":
    sys.exit(main())
