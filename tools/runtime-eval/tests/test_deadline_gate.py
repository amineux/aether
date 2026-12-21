"""Observed shared-deadline budgets, including actual runtime exit/replay behavior."""
import copy
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

from aether_eval.common import write_json
from aether_eval.report import render
from aether_eval.scenario import DEFAULT, read_json, validate
from aether_eval.worker import summarize


class DeadlineGateTests(unittest.TestCase):
    def scenario(self):
        scenario = copy.deepcopy(DEFAULT)
        scenario.update(samples=3, rounds=2)
        return scenario

    def summary(self, maximum=None, slow='shared'):
        scenario = self.scenario()
        if maximum is not None:
            scenario['workloads'][0]['max_deadline_miss_rate'] = maximum
        samples = [dict(workload=job['name'], phase=phase, round=r, sample=i,
                        latency_ms=21 if phase == slow and i == 0 else 20)
                   for job in scenario['workloads'] for phase in ('solo', 'shared')
                   for r in range(2) for i in range(3)]
        return summarize(scenario, samples)

    def test_invalid_budgets_and_missing_deadline_refused(self):
        for value in (-0.01, 1.01, 10**400, True, '0', None, float('nan'), float('inf')):
            with self.subTest(value=value):
                scenario = self.scenario()
                scenario['workloads'][0]['max_deadline_miss_rate'] = value
                with self.assertRaises(ValueError):
                    validate(scenario)
        scenario = self.scenario()
        scenario['workloads'][1]['max_deadline_miss_rate'] = 0
        with self.assertRaisesRegex(ValueError, 'requires deadline_ms'):
            validate(scenario)

    def test_inclusive_budget_boundary_and_no_p95_gate(self):
        for limit, status in [(0, 'failed'), (0.3, 'failed'), (1 / 3, 'passed'), (1, 'passed')]:
            with self.subTest(limit=limit):
                summary = self.summary(limit)
                entry = summary['image-preprocess']
                self.assertEqual({'solo': 0, 'shared': 2}, entry['deadline_misses'])
                self.assertEqual(6, entry['shared']['count'])
                self.assertEqual(1 / 3, entry['deadline_gate']['shared_miss_rate'])
                self.assertEqual(status, entry['deadline_gate']['status'])
                self.assertEqual(limit, entry['deadline_gate']['max_deadline_miss_rate'])
                self.assertEqual('not_requested', entry['latency_gate']['status'])
                self.assertNotIn('deadline_gate', summary['feature-projection'])

    def test_zero_budget_uses_shared_calls_and_deadline_equality(self):
        entry = self.summary(0, slow='solo')['image-preprocess']
        self.assertEqual({'solo': 2, 'shared': 0}, entry['deadline_misses'])
        self.assertEqual('passed', entry['deadline_gate']['status'])

    def test_deadline_without_budget_remains_descriptive(self):
        entry = self.summary()['image-preprocess']
        self.assertEqual('not_requested', entry['deadline_gate']['status'])
        self.assertIsNone(entry['deadline_gate']['max_deadline_miss_rate'])
        self.assertEqual(2, entry['deadline_misses']['shared'])

    def test_html_shows_failure_and_requested_limit(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory)
            render(dict(summary=self.summary(0.3), complete=True, passed=False), path)
            html = (path / 'report.html').read_text()
        self.assertIn('NEEDS ATTENTION', html)
        self.assertNotIn('CHECKS PASSED', html)
        self.assertIn('failed (≤ 30%)', html)
        self.assertIn('not a real-time guarantee', html)
        self.assertIn('Hardware isolation: unsupported', html)


@unittest.skipUnless(os.environ.get('AETHER_IREE_TEST') == '1', 'enable actual IREE execution')
class RealDeadlineGateTests(unittest.TestCase):
    def test_failed_gate_replays_and_permissive_gate_passes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            scenario = copy.deepcopy(DEFAULT)
            scenario.update(samples=3, rounds=1, warmup=0, max_p95_slowdown=1e12)
            scenario['workloads'][0].update(shape=[8, 8], deadline_ms=1e-12,
                                             max_deadline_miss_rate=0)
            scenario['workloads'][1]['shape'] = [8, 8, 8]
            write_json(root / 'scenario.json', scenario)

            def call(expected_code, *args):
                proc = subprocess.run([sys.executable, '-m', 'aether_eval.cli', *map(str, args)],
                                      capture_output=True, text=True, timeout=120)
                self.assertEqual(expected_code, proc.returncode, proc.stdout + proc.stderr)

            call(1, 'run', root / 'scenario.json', '--output', root / 'failed')
            call(1, 'replay', root / 'failed', '--output', root / 'replayed')
            for name in ('failed', 'replayed'):
                result = read_json(root / name / 'result.json')
                self.assertTrue(result['complete'])
                self.assertFalse(result['passed'])
                self.assertTrue(all(c['passed'] for c in result['checks']))
                self.assertTrue(all(v['latency_gate']['status'] == 'passed' for v in result['summary'].values()))
                self.assertEqual('failed', result['summary']['image-preprocess']['deadline_gate']['status'])
                self.assertEqual({'solo': 3, 'shared': 3}, result['summary']['image-preprocess']['deadline_misses'])
                self.assertEqual('unsupported', result['kernel_policy_enforcement']['status'])
                self.assertNotIn('CHECKS PASSED', (root / name / 'report.html').read_text())
            self.assertTrue(read_json(root / 'replayed/result.json')['replay'])
            scenario['workloads'][0]['max_deadline_miss_rate'] = 1
            write_json(root / 'scenario.json', scenario)
            call(0, 'run', root / 'scenario.json', '--output', root / 'permissive')
            result = read_json(root / 'permissive/result.json')
            self.assertTrue(result['passed'])
            self.assertEqual('passed', result['summary']['image-preprocess']['deadline_gate']['status'])
