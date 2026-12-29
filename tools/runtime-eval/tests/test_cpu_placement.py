"""Environment capture distinguishes host CPU count from placement eligibility."""
import types
import unittest
from unittest.mock import Mock, patch

from aether_eval.common import environment


class CpuPlacementTests(unittest.TestCase):
    def capture(self, **os_fields):
        with patch('aether_eval.common.os', types.SimpleNamespace(cpu_count=lambda: 16, **os_fields)):
            metadata = environment()
        self.assertEqual(16, metadata['cpu_count'])
        return metadata['cpu_affinity_ids']

    def test_affinity_records_sorted_noncontiguous_cpu_ids(self):
        get_affinity = Mock(return_value={9, 2, 5})
        self.assertEqual([2, 5, 9], self.capture(sched_getaffinity=get_affinity))
        get_affinity.assert_called_once_with(0)

    def test_affinity_reports_unavailable_without_the_api(self):
        self.assertIsNone(self.capture())

    def test_affinity_query_failure_does_not_prevent_environment_capture(self):
        for error in (OSError('unavailable'), NotImplementedError()):
            with self.subTest(error=type(error)):
                self.assertIsNone(self.capture(sched_getaffinity=Mock(side_effect=error)))
