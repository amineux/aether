"""Compare independently captured counts only when recorded inputs match."""
import contextlib
import copy
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest

from aether_eval.compare_runs import compare, main
from aether_eval.scenario import DEFAULT


class CompareRunsTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base, self.trial = [Path(tmp.name) / name for name in ('base', 'trial')]
        self.scenario = copy.deepcopy(DEFAULT)
        self.scenario.update(samples=3, rounds=1)
        self.scenario['workloads'][0]['deadline_ms'] = 10
        self.result = dict(schema='aether-runtime-eval/v1', adapter='iree-cpu',
                           complete=True, passed=True, sample_file='samples.json',
                           environment=dict(
                               toolkit_version='1', python='3.12', platform='Linux-test',
                               machine='x86_64', cpu_affinity_ids=[1, 4],
                               packages={'iree-base-compiler': '1', 'iree-base-runtime': '1', 'numpy': '1'},
                               source={'commit': 'a' * 40, 'changes': ''},
                           ))
        self.write_bundle(self.base, ((10, 9, 11), (9, 11, 12)))
        self.write_bundle(self.trial, ((9, 11, 12), (10, 9, 11)))

    @staticmethod
    def write(path, data):
        path.write_text(json.dumps(data), encoding='utf-8')

    def write_bundle(self, directory, phases):
        (directory / 'artifacts').mkdir(parents=True)
        self.write(directory / 'scenario.json', self.scenario)
        self.write(directory / 'result.json', self.result)
        rows = []
        for job in self.scenario['workloads']:
            for ext in ('mlir', 'vmfb', 'npz'):
                # These are deliberately inert fixture bytes; comparing runs
                # reads content and never loads a runtime or executes a model.
                (directory / f'artifacts/{job["name"]}.{ext}').write_bytes(ext.encode())
            for phase, times in zip(('solo', 'shared'), phases, strict=True):
                rows.extend(dict(workload=job['name'], round=0, sample=index, phase=phase,
                                 latency_ms=latency) for index, latency in enumerate(times))
        self.write(directory / 'samples.json', rows)
        self.rehash(directory)

    def rehash(self, directory):
        files = [directory / 'scenario.json', *(directory / 'artifacts').iterdir()]
        self.write(directory / 'artifacts.json', dict(
            schema='aether-artifacts/v1',
            sha256={p.relative_to(directory).as_posix(): hashlib.sha256(p.read_bytes()).hexdigest()
                    for p in files},
        ))

    def test_complete_failed_gate_is_retained_and_quota_may_differ(self):
        right = copy.deepcopy(self.result)
        right.update(passed=False, host_overlap={'gate': {'status': 'failed'}})
        right['environment']['cpu_bandwidth'] = {'status': 'limited', 'quota_us': 50000, 'period_us': 100000}
        right['cpu_throttling'] = dict(status='observed',
                                       deltas=dict(nr_periods=4, nr_throttled=1, throttled_usec=360))
        self.write(self.trial / 'result.json', right)
        result = compare(self.base, self.trial)
        self.assertTrue(result['baseline']['passed'])
        self.assertFalse(result['candidate']['passed'])
        self.assertEqual('failed', result['candidate']['overlap_gate'])
        self.assertEqual('unavailable', result['baseline']['cpu_bandwidth']['status'])
        self.assertEqual(50000, result['candidate']['cpu_bandwidth']['quota_us'])
        self.assertEqual(1, result['candidate']['cpu_throttling']['deltas']['nr_throttled'])
        self.assertEqual({
            'image-preprocess': {'deadline_ms': 10, 'observations_per_phase': 3,
                                 'baseline_on_time': {'solo': 2, 'shared': 1},
                                 'candidate_on_time': {'solo': 1, 'shared': 2},
                                 'delta_on_time': {'solo': -1, 'shared': 1}},
        }, result['workloads'])

    def test_tampered_bytes_fail_even_when_the_two_manifests_match(self):
        (self.trial / 'artifacts/image-preprocess.vmfb').write_bytes(b'different')
        with self.assertRaisesRegex(ValueError, 'Artifact digest does not match'):
            compare(self.base, self.trial)

    def test_rehashed_different_artifacts_are_not_a_matched_comparison(self):
        (self.trial / 'artifacts/image-preprocess.vmfb').write_bytes(b'different')
        self.rehash(self.trial)
        with self.assertRaisesRegex(ValueError, 'artifact digests differ'):
            compare(self.base, self.trial)

    def test_extra_entries_are_refused(self):
        (self.trial / 'artifacts/extra').write_bytes(b'unexpected')
        self.rehash(self.trial)
        with self.assertRaisesRegex(ValueError, 'artifact manifest'):
            compare(self.base, self.trial)

    def test_matching_bad_metadata_or_valid_but_different_metadata_is_refused(self):
        cases = [
            ('cpu_affinity_ids', None, 'nonempty CPU affinity'),
            ('cpu_affinity_ids', [True, 4], 'nonempty CPU affinity'),
            ('source', {'commit': 'a' * 40, 'changes': ' M file'}, 'clean source commit'),
            ('packages', {'numpy': '1'}, 'package versions'),
            ('cpu_affinity_ids', [4], 'affinity differ'),
            ('platform', 'different', 'platform.*differ'),
        ]
        for key, value, error in cases:
            with self.subTest(key=key, value=value):
                self.write(self.trial / 'result.json', self.result | {
                    'environment': self.result['environment'] | {key: value},
                })
                with self.assertRaisesRegex(ValueError, error):
                    compare(self.base, self.trial)

    def test_cli_rejects_incomplete_capture_without_output(self):
        self.write(self.trial / 'result.json', self.result | {'complete': False})
        with contextlib.redirect_stdout(io.StringIO()) as stdout, \
                contextlib.redirect_stderr(io.StringIO()) as stderr:
            self.assertEqual(1, main([str(self.base), str(self.trial)]))
        self.assertEqual('', stdout.getvalue())
        self.assertIn('Expected a complete', stderr.getvalue())
