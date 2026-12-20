"""Exercise the actual summary-to-HTML path without an installed IREE runtime."""
import tempfile
import unittest
from pathlib import Path

from aether_eval.report import render
from aether_eval.scenario import DEFAULT
from aether_eval.worker import summarize


class DeadlineReportTests(unittest.TestCase):
    def html(self, result):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            render(result, output)
            return (output / 'report.html').read_text(encoding='utf-8')

    def test_deadline_is_descriptive(self):
        scenario = dict(DEFAULT, samples=3, rounds=2)
        for slow, change in [('shared', '+33.33'), ('solo', '-33.33')]:
            with self.subTest(slow=slow):
                samples = [
                    dict(workload=job['name'], phase=phase, round=r, sample=i,
                         latency_ms=21 if phase == slow and i == 0 else 20)
                    for job in scenario['workloads'] for phase in ('solo', 'shared')
                    for r in range(2) for i in range(3)
                ]
                summary = summarize(scenario, samples)
                html = self.html(dict(summary=summary, complete=True, passed=True))
                table = html.split('<h2>Deadline misses</h2>')[1].split('</table>')[0]
                self.assertIn('image-preprocess', table)
                self.assertNotIn('feature-projection', table)
                self.assertIn('20 ms', table)
                counts = ('0/6', '2/6') if slow == 'shared' else ('2/6', '0/6')
                self.assertIn(f'<td>{counts[0]}</td><td>{counts[1]}</td>', table)
                self.assertIn(f'{change} pp', table)
                self.assertIn('CHECKS PASSED', html)
                self.assertIn('Hardware isolation: unsupported', html)

    def test_incomplete_report_does_not_imply_zero_misses(self):
        html = self.html({})
        self.assertNotIn('Deadline misses', html)
        self.assertIn('NEEDS ATTENTION', html)
