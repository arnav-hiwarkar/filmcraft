"""Controls for the fork CI gate. These run without Cargo."""

from copy import deepcopy
import unittest

from report import gate


def run():
    return {
        "inputs": {"sha": "head", "seed": 21},
        "rows": [
            {
                "edit": "Local change",
                "affected_frames": [60, 120],
                "moved": None,
                "counts": {"segments": 90, "rekeyed": 1, "dirty_minimum": 1, "rekeyed_frames": 60},
                "checks": {
                    "dependent_windows": 1,
                    "dependent_kept_key": [],
                    "unaffected_windows": 89,
                    "unaffected_changed_key": [],
                    "regridded_windows": 0,
                    "removed_windows": 0,
                },
                "median_ms": 45,
                "ms_per_segment": 0.5,
            }
        ],
    }


def both(change):
    first = run()
    change(first["rows"][0])
    return gate(first, deepcopy(first))


class ReportGate(unittest.TestCase):
    def test_exact_invalidation_passes(self):
        self.assertEqual(gate(run(), run()), [])

    def test_timing_can_vary_between_identical_head_runs(self):
        first, repeat = run(), run()
        repeat["rows"][0]["ms_per_segment"] = 0.7
        self.assertEqual(gate(first, repeat), [])

    def test_same_size_result_with_different_counts_fails(self):
        first, repeat = run(), run()
        repeat["rows"][0]["counts"]["rekeyed_frames"] = 59
        self.assertTrue(gate(first, repeat))

    def test_different_checks_fail(self):
        first, repeat = run(), run()
        repeat["rows"][0]["checks"]["removed_windows"] = 1
        self.assertTrue(gate(first, repeat))

    def test_different_inputs_fail(self):
        first, repeat = run(), run()
        repeat["inputs"]["seed"] += 1
        self.assertTrue(gate(first, repeat))

    def test_either_head_run_can_fail_the_cost_gate(self):
        first, repeat = run(), run()
        repeat["rows"][0]["ms_per_segment"] = 1.01
        self.assertTrue(gate(first, repeat))

    def test_a_dependent_window_that_keeps_its_key_fails(self):
        # two repeatable runs that re-key nothing for a one-window edit
        def stale(row):
            row["counts"].update(rekeyed=0, rekeyed_frames=0)
            row["checks"]["dependent_kept_key"] = [60]

        self.assertTrue(both(stale))

    def test_an_unaffected_window_that_changes_key_fails(self):
        # a display-only edit that re-keys a window
        def display(row):
            row["affected_frames"] = None
            row["counts"].update(rekeyed=1, dirty_minimum=0)
            row["checks"].update(dependent_windows=0, unaffected_windows=90, unaffected_changed_key=[0])

        self.assertTrue(both(display))

    def test_an_edit_no_window_covers_fails(self):
        def uncovered(row):
            row["checks"].update(dependent_windows=0, unaffected_windows=90)

        self.assertTrue(both(uncovered))

    def test_a_broad_edit_that_rekeys_exactly_its_windows_passes(self):
        def broad(row):
            row["affected_frames"] = [0, 480]
            row["counts"].update(rekeyed=8, dirty_minimum=8)
            row["checks"].update(dependent_windows=8, unaffected_windows=82)

        self.assertEqual(both(broad), [])

    def test_local_edit_cap_includes_regridded_windows_in_either_head(self):
        first = run()
        row = first["rows"][0]
        row["edit"] = "Tail trim"
        row["counts"].update(rekeyed=2, rekeyed_frames=90)
        row["checks"].update(regridded_windows=1, unaffected_windows=88)
        self.assertEqual(gate(first, deepcopy(first)), [])

        over_cap = deepcopy(first)
        row = over_cap["rows"][0]
        row["counts"].update(rekeyed=3, rekeyed_frames=120)
        row["checks"].update(regridded_windows=2, unaffected_windows=87)
        for left, right, rejected_runs in [
            (over_cap, over_cap, ["head 1", "head 2"]),
            (over_cap, first, ["head 1"]),
            (first, over_cap, ["head 2"]),
        ]:
            with self.subTest(rejected_runs=rejected_runs):
                cap_failures = [failure.split(",")[0] for failure in gate(left, right) if "local edit cap" in failure]
                self.assertEqual(cap_failures, rejected_runs)

    def test_regridded_and_removed_windows_are_reported_not_failed(self):
        def trim(row):
            row["checks"].update(regridded_windows=1, removed_windows=1)

        self.assertEqual(both(trim), [])


if __name__ == "__main__":
    unittest.main()
