"""Deterministic overlap-ratio buckets from synthetic monotonic windows."""
import copy
import tempfile
import unittest
from pathlib import Path

from aether_eval.report import render
from aether_eval.scenario import DEFAULT
from aether_eval.worker import (
    overlap_bucket,
    overlap_ns,
    overlap_ratio,
    summarize,
    summarize_overlap,
    summarize_tail_attribution,
)


NS = 1_000_000  # 1 ms in nanoseconds


def windows_for(pairs):
    """pairs: iterable of ((start_ms, end_ms), (start_ms, end_ms))."""
    left, right = [], []
    for (a0, a1), (b0, b1) in pairs:
        left.append((int(a0 * NS), int(a1 * NS)))
        right.append((int(b0 * NS), int(b1 * NS)))
    return [left, right]


class OverlapRatioTests(unittest.TestCase):
    def test_zero_partial_and_full_overlap_ratios(self):
        self.assertEqual(0.0, overlap_ratio((0, 100), (100, 200)))
        self.assertEqual(0.0, overlap_ratio((0, 100), (150, 250)))
        self.assertEqual(0.25, overlap_ratio((0, 100), (75, 175)))
        self.assertEqual(0.5, overlap_ratio((0, 100), (50, 150)))
        self.assertEqual(1.0, overlap_ratio((10, 20), (10, 20)))
        self.assertEqual(1.0, overlap_ratio((10, 20), (0, 30)))
        self.assertEqual(overlap_ratio((0, 100), (75, 175)), overlap_ratio((75, 175), (0, 100)))

    def test_unequal_durations_yield_per_call_ratios(self):
        long_call, short_call = (0, 100), (0, 50)
        self.assertEqual(0.5, overlap_ratio(long_call, short_call))
        self.assertEqual(1.0, overlap_ratio(short_call, long_call))
        self.assertEqual([50], overlap_ns([long_call], [short_call]))

    def test_zero_duration_call_has_zero_ratio(self):
        self.assertEqual(0.0, overlap_ratio((5, 5), (0, 10)))
        self.assertEqual(0.0, overlap_ratio((5, 5), (5, 5)))
        self.assertEqual('0%', overlap_bucket(overlap_ratio((5, 5), (0, 10))))

    def test_bucket_boundaries(self):
        self.assertEqual('0%', overlap_bucket(0.0))
        self.assertEqual('(0%, 50%]', overlap_bucket(0.01))
        self.assertEqual('(0%, 50%]', overlap_bucket(0.5))
        self.assertEqual('(50%, 100%]', overlap_bucket(0.5000001))
        self.assertEqual('(50%, 100%]', overlap_bucket(1.0))


class TailAttributionTests(unittest.TestCase):
    def scenario(self, samples=3, rounds=1):
        return dict(copy.deepcopy(DEFAULT), samples=samples, rounds=rounds)

    def test_buckets_cover_zero_partial_and_full_overlap(self):
        scenario = self.scenario(samples=3, rounds=1)
        # sample 0: disjoint 0%; sample 1: 25% partial; sample 2: identical 100%
        windows = [windows_for([
            ((0, 10), (20, 30)),
            ((0, 10), (7.5, 17.5)),
            ((0, 10), (0, 10)),
        ])]
        measured = summarize_tail_attribution(scenario, windows)
        left = measured['by_round_ratio']['image-preprocess'][0]
        right = measured['by_round_ratio']['feature-projection'][0]
        self.assertEqual([0.0, 0.25, 1.0], left)
        self.assertEqual([0.0, 0.25, 1.0], right)
        buckets = measured['by_workload']['image-preprocess']['buckets']
        self.assertEqual(1, buckets['0%']['count'])
        self.assertEqual(1, buckets['(0%, 50%]']['count'])
        self.assertEqual(1, buckets['(50%, 100%]']['count'])
        self.assertEqual(10.0, buckets['0%']['p50_ms'])
        self.assertEqual(10.0, buckets['(50%, 100%]']['p95_ms'])
        delta = measured['by_workload']['image-preprocess']['high_vs_low']
        self.assertEqual(0.0, delta['p50_delta_ms'])
        self.assertEqual(0.0, delta['p95_delta_ms'])
        self.assertEqual('host-observed concurrency', measured['evidence'])
        self.assertIs(False, measured['hardware_isolation_proof'])

    def test_high_vs_low_p50_p95_deltas(self):
        scenario = self.scenario(samples=4, rounds=1)
        # Two 0% calls of 10 ms and 20 ms; two 100% calls of 30 ms and 40 ms.
        windows = [windows_for([
            ((0, 10), (20, 30)),
            ((0, 20), (40, 60)),
            ((0, 30), (0, 30)),
            ((0, 40), (0, 40)),
        ])]
        measured = summarize_tail_attribution(scenario, windows)
        entry = measured['by_workload']['image-preprocess']
        self.assertEqual(2, entry['buckets']['0%']['count'])
        self.assertEqual(10.0, entry['buckets']['0%']['p50_ms'])
        self.assertEqual(20.0, entry['buckets']['0%']['p95_ms'])
        self.assertEqual(2, entry['buckets']['(50%, 100%]']['count'])
        self.assertEqual(30.0, entry['buckets']['(50%, 100%]']['p50_ms'])
        self.assertEqual(40.0, entry['buckets']['(50%, 100%]']['p95_ms'])
        self.assertEqual(20.0, entry['high_vs_low']['p50_delta_ms'])
        self.assertEqual(20.0, entry['high_vs_low']['p95_delta_ms'])

    def test_zero_duration_calls_do_not_break_bucket_stats(self):
        scenario = self.scenario(samples=3, rounds=1)
        windows = [[
            [(0, 10 * NS), (5 * NS, 5 * NS), (0, 10 * NS)],
            [(20 * NS, 30 * NS), (0, 10 * NS), (0, 10 * NS)],
        ]]
        measured = summarize_tail_attribution(scenario, windows)
        left = measured['by_workload']['image-preprocess']
        self.assertEqual([0.0, 0.0, 1.0], measured['by_round_ratio']['image-preprocess'][0])
        self.assertEqual(2, left['buckets']['0%']['count'])
        self.assertEqual(10.0, left['buckets']['0%']['p50_ms'])
        self.assertEqual(10.0, left['buckets']['0%']['p95_ms'])
        self.assertEqual(1, left['buckets']['(50%, 100%]']['count'])
        self.assertEqual(0.0, left['high_vs_low']['p50_delta_ms'])

    def test_single_bucket_round_leaves_deltas_unavailable(self):
        scenario = self.scenario(samples=3, rounds=1)
        windows = [windows_for([
            ((0, 10), (0, 10)),
            ((20, 30), (20, 30)),
            ((40, 50), (40, 50)),
        ])]
        measured = summarize_tail_attribution(scenario, windows)
        entry = measured['by_workload']['feature-projection']
        self.assertEqual(0, entry['buckets']['0%']['count'])
        self.assertIsNone(entry['buckets']['0%']['p95_ms'])
        self.assertEqual(3, entry['buckets']['(50%, 100%]']['count'])
        self.assertIsNone(entry['high_vs_low']['p50_delta_ms'])
        self.assertIsNone(entry['high_vs_low']['p95_delta_ms'])

    def test_summarize_overlap_without_windows_keeps_legacy_keys(self):
        scenario = self.scenario(samples=4, rounds=2)
        intervals = [[1, 2, 3, 4], [0, 0, 1, 0]]
        measured = summarize_overlap(scenario, intervals)
        self.assertEqual(
            {'pairs', 'overlapping_pairs', 'by_round_ns', 'gate'},
            set(measured),
        )
        self.assertEqual(intervals, measured['by_round_ns'])

    def test_summarize_overlap_with_windows_adds_optional_fields(self):
        scenario = self.scenario(samples=3, rounds=1)
        pair_windows = windows_for([
            ((0, 10), (20, 30)),
            ((0, 10), (7.5, 17.5)),
            ((0, 10), (0, 10)),
        ])
        intervals = [overlap_ns(*pair_windows)]
        measured = summarize_overlap(scenario, intervals, [pair_windows])
        self.assertEqual(intervals, measured['by_round_ns'])
        self.assertEqual([0.0, 0.25, 1.0], measured['by_round_ratio']['image-preprocess'][0])
        self.assertIn('tail_attribution', measured)
        self.assertEqual('not_requested', measured['gate']['status'])

    def test_missing_windows_are_rejected(self):
        scenario = self.scenario(samples=3, rounds=1)
        with self.assertRaises(ValueError):
            summarize_tail_attribution(scenario, [])
        with self.assertRaises(ValueError):
            summarize_tail_attribution(scenario, [windows_for([((0, 10), (0, 10))])])


class AttributionReportTests(unittest.TestCase):
    def html(self, result):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            render(result, output)
            return (output / 'report.html').read_text(encoding='utf-8')

    def latency_summary(self):
        scenario = dict(copy.deepcopy(DEFAULT), samples=3, rounds=1)
        samples = [
            dict(workload=job['name'], phase=phase, round=0, sample=i, latency_ms=x)
            for job in scenario['workloads']
            for phase, values in (('solo', [1, 2, 3]), ('shared', [2, 4, 6]))
            for i, x in enumerate(values)
        ]
        return summarize(scenario, samples)

    def test_html_labels_host_observed_evidence(self):
        scenario = dict(copy.deepcopy(DEFAULT), samples=3, rounds=1)
        pair_windows = windows_for([
            ((0, 10), (20, 30)),
            ((0, 10), (7.5, 17.5)),
            ((0, 10), (0, 10)),
        ])
        overlap = summarize_overlap(scenario, [overlap_ns(*pair_windows)], [pair_windows])
        html = self.html(dict(summary=self.latency_summary(), complete=True, passed=True,
                              host_overlap=overlap))
        self.assertIn('Overlap-Stratified Tail Attribution', html)
        self.assertIn('Host-observed concurrency evidence', html)
        self.assertIn('not hardware isolation proof', html)
        self.assertIn('(0%, 50%]', html)
        self.assertIn('(50%, 100%]', html)
        self.assertIn('image-preprocess', html)
        self.assertIn('Hardware isolation: unsupported', html)

    def test_older_json_summaries_still_render(self):
        legacy_without_gate = {
            'pairs': 6,
            'overlapping_pairs': 4,
            'by_round_ns': [[1, 0, 2], [3, 4, 0]],
        }
        html = self.html(dict(summary=self.latency_summary(), complete=True, passed=True,
                              host_overlap=legacy_without_gate))
        self.assertIn('4/6 pairs had overlapping', html)
        self.assertNotIn('Overlap-Stratified Tail Attribution', html)
        self.assertIn('CHECKS PASSED', html)

        legacy_with_gate = dict(legacy_without_gate, gate={
            'status': 'not_requested',
            'min_host_overlap_rate': None,
            'worst_round_rate': 0.5,
        })
        html = self.html(dict(summary=self.latency_summary(), complete=True, passed=True,
                              host_overlap=legacy_with_gate))
        self.assertIn('Lowest round overlap: 50.00%', html)
        self.assertNotIn('Overlap-Stratified Tail Attribution', html)

        html = self.html(dict(complete=False, passed=False, error='stopped'))
        self.assertNotIn('Shared host timing', html)
        self.assertIn('NEEDS ATTENTION', html)
