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
                "counts": {"segments": 90, "rekeyed": 2, "dirty_minimum": 2, "rekeyed_frames": 120},
                "median_ms": 45,
                "ms_per_segment": 0.5,
            }
        ],
    }


class ReportGate(unittest.TestCase):
    def test_timing_can_vary_between_identical_head_runs(self):
        first, repeat = run(), run()
        repeat["rows"][0]["ms_per_segment"] = 0.7
        self.assertEqual(gate(first, repeat), [])

    def test_same_size_result_with_different_counts_fails(self):
        first, repeat = run(), run()
        repeat["rows"][0]["counts"]["rekeyed_frames"] = 119
        self.assertTrue(gate(first, repeat))

    def test_different_inputs_fail(self):
        first, repeat = run(), run()
        repeat["inputs"]["seed"] += 1
        self.assertTrue(gate(first, repeat))

    def test_either_head_run_can_fail_the_cost_gate(self):
        first, repeat = run(), run()
        repeat["rows"][0]["ms_per_segment"] = 1.01
        self.assertTrue(gate(first, repeat))

    def test_local_edit_fails_when_more_than_two_segments_rekey(self):
        first = run()
        first["rows"][0]["counts"].update(rekeyed=3, dirty_minimum=0)
        self.assertTrue(gate(first, deepcopy(first)))

    def test_broad_edit_is_outside_the_local_gate(self):
        first = run()
        first["rows"][0]["counts"].update(rekeyed=8, dirty_minimum=4)
        self.assertEqual(gate(first, deepcopy(first)), [])


if __name__ == "__main__":
    unittest.main()
