"""Cgroup bandwidth evidence describes the visible hierarchy, or is unknown."""
from pathlib import Path
import tempfile
import unittest

from aether_eval.cpu_quota import cpu_bandwidth


class CpuBandwidthTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.proc = Path(tmp.name) / 'proc'
        self.mount = Path(tmp.name) / 'cgroup'
        self.proc.mkdir()
        (self.mount / 'slice' / 'job').mkdir(parents=True)
        self.mountinfo = f'12 1 0:31 / {self.mount} rw - cgroup2 none rw\n'
        self.write(self.proc / 'mountinfo', self.mountinfo)
        self.write(self.proc / 'cgroup', '0::/slice/job\n')
        self.write(self.mount / 'cgroup.controllers', 'cpu cpuset memory\n')
        self.write(self.mount / 'slice' / 'cpu.max', 'max 100000\n')
        self.write(self.mount / 'slice' / 'job' / 'cpu.max', 'max 100000\n')

    @staticmethod
    def write(path, value):
        path.write_text(value, encoding='utf-8')

    def assert_bandwidth(self, status, quota_us=None, period_us=None):
        self.assertEqual({'status': status, 'quota_us': quota_us, 'period_us': period_us},
                         cpu_bandwidth(self.proc, self.mount))

    def test_uses_tightest_ancestor_ratio_not_smallest_numerator(self):
        self.write(self.mount / 'slice' / 'cpu.max', '50000 100000\n')
        self.write(self.mount / 'slice' / 'job' / 'cpu.max', '30000 50000\n')
        self.assert_bandwidth('limited', 50000, 100000)
        self.write(self.mount / 'slice' / 'job' / 'cpu.max', '25000 100000\n')
        self.assert_bandwidth('limited', 25000, 100000)

    def test_reads_namespaced_root_limit_when_it_exists(self):
        self.write(self.mount / 'cpu.max', '10000 100000\n')
        self.assert_bandwidth('limited', 10000, 100000)
        self.write(self.proc / 'cgroup', '0::/\n')
        self.assert_bandwidth('limited', 10000, 100000)

    def test_visible_hierarchy_can_be_unlimited_without_root_cpu_max(self):
        self.assert_bandwidth('unlimited')

    def test_does_not_guess_layout_or_nonunified_controller(self):
        mountinfo = self.proc / 'mountinfo'
        for bad in ('', self.mountinfo.replace(' / ', ' /slice '),
                    self.mountinfo.replace('cgroup2', 'cgroup'),
                    self.mountinfo + f'13 1 0:32 / {self.mount} rw - tmpfs none rw\n'):
            with self.subTest(mountinfo=bad):
                self.write(mountinfo, bad)
                self.assert_bandwidth('unavailable')
        self.write(mountinfo, self.mountinfo)
        member = self.proc / 'cgroup'
        for bad in ('2:cpu:/slice/job\n', '0::/slice/job\n2:cpu,cpuacct:/slice/job\n',
                    '0::/../slice/job\n', '0::/slice/job\n0::/\n'):
            with self.subTest(membership=bad):
                self.write(member, bad)
                self.assert_bandwidth('unavailable')

    def test_missing_controller_or_child_cpu_max_does_not_mean_unlimited(self):
        controllers = self.mount / 'cgroup.controllers'
        self.write(controllers, 'cpuset memory\n')
        self.assert_bandwidth('unavailable')
        self.write(controllers, 'cpu\n')
        (self.mount / 'slice' / 'job' / 'cpu.max').unlink()
        self.assert_bandwidth('unavailable')

    def test_malformed_ancestor_never_hides_a_possible_tighter_limit(self):
        self.write(self.mount / 'slice' / 'job' / 'cpu.max', '10000 100000\n')
        for bad in ('garbage', 'max 0', '0 100000', '-1 100000', '0.5 1', '1 2 extra'):
            with self.subTest(cpu_max=bad):
                self.write(self.mount / 'slice' / 'cpu.max', bad)
                self.assert_bandwidth('unavailable')
