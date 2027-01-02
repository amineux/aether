import copy
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from aether_eval import cli
from aether_eval.common import digest, write_json, run_process
from aether_eval.report import render
from aether_eval.scenario import DEFAULT, read_json, validate
from aether_eval.worker import stats, summarize, summarize_overlap


class ScenarioTests(unittest.TestCase):
    def test_default_valid(self):
        validate(copy.deepcopy(DEFAULT))

    def test_overlap_threshold_range(self):
        for value in (0, 0.8, 1):
            validate(dict(DEFAULT, min_host_overlap_rate=value))
        for value in (True, None, '0.8', -0.1, 1.1, float('nan'), float('inf'), 10**1000):
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'min_host_overlap_rate'):
                validate(dict(DEFAULT, min_host_overlap_rate=value))

    def test_bad_values(self):
        for key, value in [('samples', True), ('samples', 0), ('rounds', 100), ('seed', -1),
                           ('timeout_seconds', 0), ('adapter', 'shell'), ('max_p95_slowdown', float('nan'))]:
            with self.subTest(key=key, value=value):
                data = copy.deepcopy(DEFAULT)
                data[key] = value
                with self.assertRaises(ValueError):
                    validate(data)

    def test_path_names_and_duplicate_jobs_rejected(self):
        for name in ('../escape', 'image-preprocess'):
            data = copy.deepcopy(DEFAULT)
            data['workloads'][1]['name'] = name
            with self.assertRaises(ValueError):
                validate(data)

    def test_unknown_field_and_oversized_shape(self):
        data = copy.deepcopy(DEFAULT)
        data['command'] = 'do something'
        with self.assertRaises(ValueError):
            validate(data)
        data.pop('command')
        data['workloads'][0]['shape'] = [1025, 2]
        with self.assertRaises(ValueError):
            validate(data)

    def test_duplicate_json_and_nan_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory) / 'scenario.json'
            for raw in ('{"seed":1,"seed":2}', '{"samples":NaN}'):
                path.write_text(raw)
                with self.assertRaises(ValueError):
                    read_json(path)


class MeasurementTests(unittest.TestCase):
    def test_overlap_gate_uses_weakest_round_and_retains_every_pair(self):
        scenario = dict(DEFAULT, samples=4, rounds=2)
        intervals = [[1, 2, 3, 4], [0, 0, 1, 0]]
        for limit, status in [(None, 'not_requested'), (0.5, 'failed'), (0.25, 'passed')]:
            with self.subTest(limit=limit):
                config = scenario if limit is None else dict(scenario, min_host_overlap_rate=limit)
                measured = summarize_overlap(config, intervals)
                self.assertEqual((5, 8), (measured['overlapping_pairs'], measured['pairs']))
                self.assertEqual(intervals, measured['by_round_ns'])
                self.assertEqual(0.25, measured['gate']['worst_round_rate'])
                self.assertEqual(status, measured['gate']['status'])
        with self.assertRaises(ValueError):
            summarize_overlap(scenario, [intervals[0], [1]])

    def samples(self):
        scenario = copy.deepcopy(DEFAULT)
        scenario.update(samples=3, rounds=1, max_p95_slowdown=1.5)
        samples = [{'workload': j['name'], 'phase': p, 'round': 0, 'sample': i, 'latency_ms': x}
                   for j in scenario['workloads'] for p, vals in [('solo', [1, 2, 3]), ('shared', [2, 4, 6])] for i, x in enumerate(vals)]
        return scenario, samples

    def test_percentile_and_gate(self):
        scenario, samples = self.samples()
        result = summarize(scenario, samples)
        for entry in result.values():
            self.assertEqual(2, entry['p95_slowdown'])
            self.assertEqual('failed', entry['latency_gate']['status'])
            self.assertEqual([2], entry['per_round_p95_slowdown'])

    def test_missing_samples_never_pass(self):
        scenario, samples = self.samples()
        with self.assertRaises(ValueError):
            summarize(scenario, samples[:-1])

    def test_invalid_latencies(self):
        for samples in ([], [0], [-1], [float('inf')], [True], ['1'], [None]):
            with self.assertRaises(ValueError):
                stats(samples)

    def test_duplicate_measurement_identity_never_passes(self):
        scenario, samples = self.samples()
        samples[1]['sample'] = samples[0]['sample']
        with self.assertRaises(ValueError):
            summarize(scenario, samples)

    def test_invalid_measurement_coordinates_never_pass(self):
        for key, value in [('round', False), ('round', -1), ('round', 1),
                           ('sample', True), ('sample', -1), ('sample', 3), ('sample', '0')]:
            with self.subTest(key=key, value=value):
                scenario, samples = self.samples()
                samples[0][key] = value
                with self.assertRaises(ValueError):
                    summarize(scenario, samples)

    def test_unaccounted_samples_never_pass(self):
        for key, value in [('workload', 'unknown'), ('phase', 'warmup')]:
            with self.subTest(key=key):
                scenario, samples = self.samples()
                extra = dict(samples[0], **{key: value})
                with self.assertRaises(ValueError):
                    summarize(scenario, samples + [extra])

    def test_missing_and_unknown_sample_fields_never_pass(self):
        for change in ('missing', 'unknown', 'not-a-record'):
            with self.subTest(change=change):
                scenario, samples = self.samples()
                if change == 'missing':
                    samples[0].pop('sample')
                elif change == 'unknown':
                    samples[0]['ignored'] = 1
                else:
                    samples[0] = None
                with self.assertRaises(ValueError):
                    summarize(scenario, samples)

    def test_complete_multiround_grid_is_order_independent(self):
        scenario, samples = self.samples()
        scenario['rounds'] = 2
        samples += [dict(record, round=1) for record in samples]
        forward = summarize(scenario, samples)
        self.assertEqual(forward, summarize(scenario, list(reversed(samples))))
        for entry in forward.values():
            self.assertEqual(6, entry['solo']['count'])
            self.assertEqual([2, 2], entry['per_round_p95_slowdown'])

    def test_no_threshold_is_not_requested(self):
        scenario, samples = self.samples()
        scenario.pop('max_p95_slowdown')
        self.assertEqual('not_requested', summarize(scenario, samples)['image-preprocess']['latency_gate']['status'])


class FailureTests(unittest.TestCase):
    def test_timeout_preserves_diagnostics(self):
        # Start the deadline only after the child has emitted its diagnostic.
        # Interpreter startup can exceed .3s on a loaded runner; timing out
        # before the print does not test preservation of existing output.
        with tempfile.TemporaryDirectory() as directory:
            ready = pathlib.Path(directory) / 'ready'
            popen = subprocess.Popen

            def start_ready(*args, **kwargs):
                proc = popen(*args, **kwargs)
                deadline = time.monotonic() + 10
                while not ready.exists():
                    if proc.poll() is not None or time.monotonic() >= deadline:
                        proc.kill()
                        out, err = proc.communicate()
                        self.fail(f'Child did not become ready: {out}{err}')
                    time.sleep(.01)
                return proc

            command = [sys.executable, '-c',
                       'import pathlib,sys,time; print("before",flush=True); '
                       'pathlib.Path(sys.argv[1]).touch(); time.sleep(30)', str(ready)]
            with patch('aether_eval.common.subprocess.Popen', side_effect=start_ready):
                code, out, err = run_process(command, .3)
        self.assertEqual(124, code)
        self.assertIn('before', out)
        self.assertIn('timed out', err)

    def test_report_escapes_failure_and_never_claims_pass(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory)
            render({'error': '<script>alert(1)</script>'}, path)
            html = (path / 'report.html').read_text()
            self.assertNotIn('<script>', html)
            self.assertNotIn('CHECKS PASSED', html)
            self.assertIn('unsupported', html)

    def test_invalid_scenario_retains_failure_report(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            scenario = root / 'bad.json'
            scenario.write_text('{broken')
            with patch('sys.argv', ['aether-eval', 'run', str(scenario), '--output', str(root / 'out')]):
                self.assertEqual(2, cli.main())
            self.assertFalse(read_json(root / 'out/result.json')['passed'])
            self.assertTrue((root / 'out/report.html').exists())

    def test_replay_rejects_tampering_before_execution(self):
        with tempfile.TemporaryDirectory() as directory:
            source, target = pathlib.Path(directory) / 'source', pathlib.Path(directory) / 'target'
            source.mkdir(); target.mkdir(); (source / 'artifacts').mkdir()
            write_json(source / 'scenario.json', DEFAULT)
            hashes = {'scenario.json': digest(source / 'scenario.json')}
            for job in DEFAULT['workloads']:
                for ext in ('mlir', 'vmfb', 'npz'):
                    name = f'artifacts/{job["name"]}.{ext}'
                    (source / name).write_text('data')
                    hashes[name] = digest(source / name)
            write_json(source / 'artifacts.json', {'schema': 'aether-artifacts/v1', 'sha256': hashes})
            (source / 'artifacts/image-preprocess.vmfb').write_text('changed')
            with self.assertRaisesRegex(ValueError, 'changed'):
                cli.copy_replay(source, target)

    def test_existing_output_is_not_overwritten(self):
        with tempfile.TemporaryDirectory() as directory:
            with patch('sys.argv', ['aether-eval', 'run', 'missing.json', '--output', directory]):
                self.assertEqual(2, cli.main())


@unittest.skipUnless(os.environ.get('AETHER_IREE_TEST') == '1', 'enable real IREE integration with AETHER_IREE_TEST=1')
class RealIreeTests(unittest.TestCase):
    def test_failed_overlap_gate_keeps_complete_measurements(self):
        from aether_eval.worker import execute

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            scenario = copy.deepcopy(DEFAULT)
            scenario.update(samples=3, rounds=1, warmup=0, min_host_overlap_rate=0.5)
            scenario['workloads'][0]['shape'] = [8, 8]
            scenario['workloads'][1]['shape'] = [8, 8, 8]
            write_json(root / 'scenario.json', scenario)
            # Make the overlap observation deterministic while exercising real
            # runtime outputs and the production result/exit path.
            with patch('aether_eval.worker.overlap_ns', return_value=[0, 0, 0]):
                self.assertEqual(1, execute(root))
            result = read_json(root / 'result.json')
            self.assertTrue(result['complete'])
            self.assertFalse(result['passed'])
            self.assertTrue(all(check['passed'] for check in result['checks']))
            self.assertEqual('failed', result['host_overlap']['gate']['status'])
            self.assertEqual(12, len(read_json(root / 'samples.json')))
            render(result, root)
            self.assertIn('Gate: failed', (root / 'report.html').read_text())

    def test_compile_measure_replay_and_regression_gate(self):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            scenario = copy.deepcopy(DEFAULT)
            scenario.update(samples=3, rounds=2, warmup=1, min_host_overlap_rate=0)
            scenario['workloads'][0]['shape'] = [8, 8]
            scenario['workloads'][1]['shape'] = [8, 8, 8]
            write_json(root / 'scenario.json', scenario)
            def call(*args):
                proc = subprocess.run([sys.executable, '-m', 'aether_eval.cli', *map(str, args)], capture_output=True, text=True, timeout=120)
                self.assertEqual(0, proc.returncode, proc.stdout + proc.stderr)
            call('run', root / 'scenario.json', '--output', root / 'first')
            result = read_json(root / 'first/result.json')
            self.assertTrue(result['passed'])
            self.assertEqual(6, len(result['checks']))
            self.assertTrue(all(c['passed'] for c in result['checks']))
            self.assertEqual('unsupported', result['hardware_isolation']['status'])
            self.assertEqual(24, len(read_json(root / 'first/samples.json')))
            call('replay', root / 'first', '--output', root / 'second')
            for run in ('first', 'second'):
                overlap = read_json(root / run / 'result.json')['host_overlap']
                self.assertEqual(6, overlap['pairs'])
                self.assertEqual([3, 3], list(map(len, overlap['by_round_ns'])))
                count = sum(ns > 0 for row in overlap['by_round_ns'] for ns in row)
                self.assertEqual(count, overlap['overlapping_pairs'])
                self.assertEqual('passed', overlap['gate']['status'])
                self.assertIn('tail_attribution', overlap)
                self.assertEqual([3, 3], list(map(len, overlap['by_round_ratio']['image-preprocess'])))
                html = (root / run / 'report.html').read_text()
                self.assertIn(f'{count}/6 pairs had overlapping', html)
                self.assertIn('Overlap-Stratified Tail Attribution', html)
                self.assertIn('Host-observed concurrency evidence', html)
            self.assertTrue(read_json(root / 'second/result.json')['replay'])
            self.assertEqual(read_json(root / 'first/artifacts.json'), read_json(root / 'second/artifacts.json'))
            scenario['max_p95_slowdown'] = 1e-12
            write_json(root / 'scenario.json', scenario)
            proc = subprocess.run([sys.executable, '-m', 'aether_eval.cli', 'run', str(root / 'scenario.json'), '--output', str(root / 'regression')], capture_output=True, text=True, timeout=120)
            self.assertEqual(1, proc.returncode, proc.stdout + proc.stderr)
            failed = read_json(root / 'regression/result.json')
            self.assertTrue(failed['complete'])
            self.assertFalse(failed['passed'])
            self.assertTrue(all(v['latency_gate']['status'] == 'failed' for v in failed['summary'].values()))
