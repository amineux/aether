"""The audit pairs observations by identity, not by input order or pooled rates."""
import contextlib
import copy
import hashlib
import io
import json
import pathlib
import tempfile
import unittest

from aether_eval.deadline_pairs import main, paired_deadlines
from aether_eval.scenario import DEFAULT


class DeadlinePairsTests(unittest.TestCase):
    def setUp(self):
        self.scenario = copy.deepcopy(DEFAULT)
        self.scenario.update(samples=4, rounds=2)
        self.scenario['workloads'][0]['deadline_ms'] = 10
        # Equal pooled rates with opposite transitions within the first round.
        # The second round has three shared losses and no shared gains.
        self.rows = [
            dict(workload=job['name'], round=round_number, sample=sample, phase=phase,
                 latency_ms=latency)
            for job in self.scenario['workloads']
            for round_number, series in enumerate((
                {'solo': (10, 9, 11, 11), 'shared': (9, 11, 10, 11)},
                {'solo': (10, 10, 10, 9), 'shared': (11, 11, 11, 9)},
            ))
            for phase, latencies in series.items()
            for sample, latency in enumerate(latencies)
        ]

    def test_equal_pooled_counts_do_not_hide_opposite_transitions(self):
        result = paired_deadlines(self.scenario, list(reversed(self.rows)))
        self.assertEqual({'image-preprocess'}, set(result))
        job = result['image-preprocess']
        self.assertEqual(8, job['pairs'])
        self.assertEqual(dict(both_on_time=2, solo_only_on_time=4,
                              shared_only_on_time=1, neither_on_time=1), job['totals'])
        self.assertEqual([
            dict(round=0, both_on_time=1, solo_only_on_time=1,
                 shared_only_on_time=1, neither_on_time=1),
            dict(round=1, both_on_time=1, solo_only_on_time=3,
                 shared_only_on_time=0, neither_on_time=0),
        ], job['by_round'])

    def test_rejects_missing_or_duplicate_observations(self):
        for rows in (self.rows[:-1], self.rows[:-1] + self.rows[:1]):
            with self.subTest(rows=len(rows)), self.assertRaises(ValueError):
                paired_deadlines(self.scenario, rows)

    def test_invalid_latency_even_when_workload_has_no_deadline(self):
        for value in (True, None, '10', 0, -1, float('inf'), float('nan'), 10**1000):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'positive finite'):
                paired_deadlines(self.scenario, self.rows[:-1] + [dict(self.rows[-1], latency_ms=value)])

    def test_cli_reads_complete_gate_failure_but_rejects_partial_bundles(self):
        with tempfile.TemporaryDirectory() as name:
            bundle = pathlib.Path(name)
            self.write_bundle(bundle)
            result = dict(schema='aether-runtime-eval/v1', adapter='iree-cpu',
                          complete=True, passed=False, sample_file='samples.json')
            with contextlib.redirect_stdout(io.StringIO()) as stdout:
                self.assertEqual(0, main([name]))
            self.assertIs(json.loads(stdout.getvalue())['recorded_run_passed'], False)
            for change in (dict(complete=False), dict(complete=1),
                           dict(schema='unknown'), dict(sample_file='other.json')):
                with self.subTest(change=change):
                    (bundle / 'result.json').write_text(json.dumps(dict(result, **change)),
                                                      encoding='utf-8')
                    with contextlib.redirect_stdout(io.StringIO()) as stdout, \
                            contextlib.redirect_stderr(io.StringIO()) as stderr:
                        self.assertEqual(1, main([name]))
                    self.assertEqual('', stdout.getvalue())
                    self.assertIn('Expected a complete', stderr.getvalue())

    def test_changed_deadline_refused_even_when_sample_identities_match(self):
        with tempfile.TemporaryDirectory() as name:
            bundle = pathlib.Path(name)
            self.write_bundle(bundle)
            self.scenario['workloads'][0]['deadline_ms'] = 20
            (bundle / 'scenario.json').write_text(json.dumps(self.scenario), encoding='utf-8')
            with contextlib.redirect_stdout(io.StringIO()) as stdout, \
                    contextlib.redirect_stderr(io.StringIO()) as stderr:
                self.assertEqual(1, main([name]))
            self.assertEqual('', stdout.getvalue())
            self.assertIn('Captured scenario digest is missing or does not match', stderr.getvalue())

    def write_bundle(self, bundle):
        scenario = json.dumps(self.scenario).encode('utf-8')
        (bundle / 'scenario.json').write_bytes(scenario)
        (bundle / 'artifacts.json').write_text(json.dumps(dict(
            schema='aether-artifacts/v1',
            sha256={'scenario.json': hashlib.sha256(scenario).hexdigest()},
        )), encoding='utf-8')
        (bundle / 'samples.json').write_text(json.dumps(self.rows), encoding='utf-8')
        (bundle / 'result.json').write_text(json.dumps(dict(
            schema='aether-runtime-eval/v1', adapter='iree-cpu',
            complete=True, passed=False, sample_file='samples.json',
        )), encoding='utf-8')
