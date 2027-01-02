"""Record the worker's elapsed wall time without changing benchmark outcomes."""
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from aether_eval import cli
from aether_eval.common import write_json
from aether_eval.scenario import DEFAULT, read_json


class WorkerElapsedTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.scenario = self.root / 'scenario.json'
        write_json(self.scenario, DEFAULT)

    def test_worker_elapsed_excludes_throttle_reads_and_report_work(self):
        for code in (0, 1, 3, 124):
            with self.subTest(worker_exit_code=code):
                output = self.root / f'out-{code}'
                args = SimpleNamespace(action='replay', output=output, bundle=self.root)
                events = []
                times = iter((8_000, 12_000))

                def replay(_source, _output):
                    events.append('copy')
                    return DEFAULT

                def clock():
                    events.append('clock')
                    return next(times)

                def snapshot():
                    events.append('throttle')
                    return None

                def worker(_command, _timeout):
                    events.append('worker')
                    if code in (0, 1):
                        write_json(output / 'result.json',
                                   {'complete': True, 'passed': code == 0})
                    return code, '', ''

                def log(_path, _text):
                    events.append('log')

                def report(_result, _output):
                    events.append('report')

                with patch.object(cli, 'copy_replay', replay), \
                     patch.object(cli.time, 'monotonic_ns', clock), \
                     patch.object(cli, 'throttle_snapshot', snapshot), \
                     patch.object(cli, 'run_process', worker), \
                     patch.object(cli, 'atomic_text', log), \
                     patch.object(cli, 'render', report), redirect_stdout(StringIO()):
                    self.assertEqual(0 if code == 0 else 1, cli.evaluate(args))
                self.assertEqual(['report', 'copy', 'throttle', 'clock', 'worker',
                                  'clock', 'throttle', 'log', 'log', 'report'], events)
                result = read_json(output / 'result.json')
                self.assertEqual(4_000, result['worker_elapsed_ns'])
                self.assertEqual(code, result['worker_exit_code'])
                self.assertIs(code in (0, 1), result['complete'])
                self.assertIs(code == 0, result['passed'])

    def test_invalid_input_has_no_worker_elapsed_time(self):
        output = self.root / 'invalid'
        write_json(self.scenario, {})
        args = SimpleNamespace(action='run', output=output, scenario=self.scenario)
        with patch.object(cli, 'run_process') as worker, \
             patch.object(cli.time, 'monotonic_ns') as clock, redirect_stderr(StringIO()):
            self.assertEqual(2, cli.evaluate(args))
        worker.assert_not_called()
        clock.assert_not_called()
        self.assertNotIn('worker_elapsed_ns', read_json(output / 'result.json'))

    def test_returned_worker_time_survives_unreadable_worker_result(self):
        output = self.root / 'malformed'
        args = SimpleNamespace(action='run', output=output, scenario=self.scenario)

        def worker(_command, _timeout):
            (output / 'result.json').write_text('{', encoding='utf-8')
            return 0, '', ''

        with patch.object(cli, 'run_process', worker), \
             patch.object(cli.time, 'monotonic_ns', side_effect=(17, 29)), \
             redirect_stderr(StringIO()):
            self.assertEqual(2, cli.evaluate(args))
        result = read_json(output / 'result.json')
        self.assertIs(False, result['complete'])
        self.assertIs(False, result['passed'])
        self.assertEqual(12, result['worker_elapsed_ns'])
