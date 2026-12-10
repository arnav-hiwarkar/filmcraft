"""Combine three M21 measurements into one Markdown artifact with JSON evidence."""

import json
from pathlib import Path
import sys


def gate(first, repeat):
    """Fail unless both head runs agree and each edit re-keys exactly the windows it changes."""

    def counts(run):
        return [
            (row["edit"], row["affected_frames"], row.get("moved"), row["counts"], row["checks"])
            for row in run["rows"]
        ]

    failures = []
    if first["inputs"] != repeat["inputs"] or counts(first) != counts(repeat):
        failures.append("Head runs disagree on inputs, edit ranges, counts or checks.")
    for label, run in [("head 1", first), ("head 2", repeat)]:
        for row in run["rows"]:
            edit = row["edit"]
            check = row["checks"]
            if row["affected_frames"] and check["dependent_windows"] == 0:
                failures.append(f"{label}, {edit}: no window covers the edited frames.")
            if check["dependent_kept_key"]:
                failures.append(
                    f"{label}, {edit}: windows the edit changes kept an earlier key "
                    f"(first frames {check['dependent_kept_key']})."
                )
            if check["unaffected_changed_key"]:
                failures.append(
                    f"{label}, {edit}: windows the edit does not touch were re-keyed "
                    f"(first frames {check['unaffected_changed_key']})."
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
        "Dependent windows overlap the edited frames and must get new keys; unaffected windows keep",
        "their bounds (after undoing a ripple) and must keep their keys; regridded windows changed bounds.",
        "Only the head runs are gated.",
        "",
        "| Run | Edit | Segments (M) | Re-keyed (M) | Re-keyed frames (M) | Dirty minimum (I) "
        "| Dependent / kept key (M) | Unaffected / changed (M) | Regridded (M) | Removed (M) "
        "| Median ms (M) | ms/segment (M) |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for label, run in runs.items():
        for row in run["rows"]:
            c = row["counts"]
            k = row["checks"]
            lines.append(
                f"| {label} | {row['edit']} | {c['segments']} | {c['rekeyed']} | "
                f"{c['rekeyed_frames']} | {c['dirty_minimum']} | "
                f"{k['dependent_windows']} / {len(k['dependent_kept_key'])} | "
                f"{k['unaffected_windows']} / {len(k['unaffected_changed_key'])} | "
                f"{k['regridded_windows']} | {k['removed_windows']} | "
                f"{row['median_ms']:.3f} | {row['ms_per_segment']:.3f} |"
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
