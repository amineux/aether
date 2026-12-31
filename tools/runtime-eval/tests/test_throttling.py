"""Group-wide throttling evidence must remain separate from pass gates."""
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from aether_eval import cli
from aether_eval.common import write_json
from aether_eval.cpu_quota import throttle_delta, throttle_snapshot
from aether_eval.scenario import DEFAULT, read_json


class ThrottlingTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.proc = self.root / 'proc'
        self.mount = self.root / 'cgroup'
        self.leaf = self.mount / 'job'
        self.proc.mkdir()
        self.leaf.mkdir(parents=True)
        (self.proc / 'mountinfo').write_text(
            f'12 1 0:31 / {self.mount} rw - cgroup2 none rw\n', encoding='utf-8')
        (self.proc / 'cgroup').write_text('0::/job\n', encoding='utf-8')
        (self.mount / 'cgroup.controllers').write_text('cpu memory\n', encoding='utf-8')
        self.stat = self.leaf / 'cpu.stat'
        self.set_counters(10, 2, 100)

    def set_counters(self, periods, throttled, usec):
        self.stat.write_text(f'usage_usec 2000\nnr_periods {periods}\n'
                             f'nr_throttled {throttled}\nthrottled_usec {usec}\n'
                             'other_counter 0\n', encoding='utf-8')

    def snapshot(self):
        return throttle_snapshot(self.proc, self.mount)

    def test_counter_delta_and_zero_are_observations(self):
        before = self.snapshot()
        for end, expected in [((10, 2, 100), (0, 0, 0)), ((13, 3, 500), (3, 1, 400))]:
            self.set_counters(*end)
            self.assertEqual(
                {'status': 'observed', 'scope': 'caller_leaf_cgroup_whole_worker',
                 'deltas': dict(zip(('nr_periods', 'nr_throttled', 'throttled_usec'), expected))},
                throttle_delta(before, self.snapshot()))

    def test_reset_and_recreated_group_do_not_produce_deltas(self):
        before = self.snapshot()
        self.set_counters(9, 2, 200)
        self.assertIsNone(throttle_delta(before, self.snapshot())['deltas'])
        self.stat.rename(self.leaf / 'old.cpu.stat')
        self.set_counters(15, 4, 600)
        self.assertEqual('unavailable', throttle_delta(before, self.snapshot())['status'])

    def test_membership_change_does_not_produce_deltas(self):
        before = self.snapshot()
        new_leaf = self.mount / 'other'
        new_leaf.mkdir()
        (new_leaf / 'cpu.stat').hardlink_to(self.stat)
        (self.proc / 'cgroup').write_text('0::/other\n', encoding='utf-8')
        self.assertEqual('unavailable', throttle_delta(before, self.snapshot())['status'])

    def test_missing_or_malformed_required_counters_are_unavailable(self):
        before = self.snapshot()
        for text in ('usage_usec 10', 'nr_periods 3\nnr_throttled -1\nthrottled_usec 10',
                     'nr_periods 3\nnr_throttled 1\nthrottled_usec 10\nnr_periods 4',
                     'nr_periods 3\nnr_throttled 1\nthrottled_usec 10 extra'):
            with self.subTest(text=text):
                self.stat.write_text(text, encoding='utf-8')
                self.assertEqual('unavailable', throttle_delta(before, self.snapshot())['status'])
        self.stat.unlink()
        self.assertIsNone(self.snapshot())

    def test_cli_records_whole_worker_deltas_without_changing_outcome(self):
        scenario = self.root / 'scenario.json'
        write_json(scenario, DEFAULT)
        for worker_code in (0, 1, 124):
            with self.subTest(worker_code=worker_code):
                self.set_counters(10, 2, 100)
                output = self.root / str(worker_code)
                args = SimpleNamespace(action='run', output=output, scenario=scenario)

                def worker(_command, _timeout):
                    self.set_counters(13, 3, 500)
                    if worker_code != 124:
                        write_json(output / 'result.json',
                                   {'complete': True, 'passed': worker_code == 0})
                    return worker_code, '', ''

                with patch.object(cli, 'throttle_snapshot', self.snapshot), \
                     patch.object(cli, 'run_process', worker), redirect_stdout(StringIO()):
                    self.assertEqual(0 if worker_code == 0 else 1, cli.evaluate(args))
                result = read_json(output / 'result.json')
                self.assertIs(result['passed'], worker_code == 0)
                self.assertEqual(worker_code, result['worker_exit_code'])
                self.assertEqual({'nr_periods': 3, 'nr_throttled': 1, 'throttled_usec': 400},
                                 result['cpu_throttling']['deltas'])

    def test_unavailable_counters_do_not_fail_a_passing_worker(self):
        output = self.root / 'out'
        scenario = self.root / 'scenario.json'
        write_json(scenario, DEFAULT)

        def worker(_command, _timeout):
            write_json(output / 'result.json', {'complete': True, 'passed': True})
            return 0, '', ''

        with patch.object(cli, 'throttle_snapshot', return_value=None), \
             patch.object(cli, 'run_process', worker), redirect_stdout(StringIO()):
            self.assertEqual(0, cli.evaluate(
                SimpleNamespace(action='run', output=output, scenario=scenario)))
        evidence = read_json(output / 'result.json')['cpu_throttling']
        self.assertEqual('unavailable', evidence['status'])
        self.assertIsNone(evidence['deltas'])
