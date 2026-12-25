"""Keep reference validation outside both concurrent measurement windows."""
import concurrent.futures
import threading
import unittest
from unittest.mock import patch

from aether_eval.worker import measure_batch, overlap_ns


class MeasurementSyncTests(unittest.TestCase):
    def test_intersection_handles_serial_touching_partial_and_nested_calls(self):
        left = [(10, 20)] * 5
        right = [(1, 8), (20, 25), (15, 25), (12, 14), (9, 21)]
        self.assertEqual([0, 0, 5, 2, 10], overlap_ns(left, right))
        self.assertEqual(overlap_ns(left, right), overlap_ns(right, left))
        with self.assertRaises(ValueError):
            overlap_ns(left, right[:-1])

    def test_waits_and_checks_are_outside_each_latency(self):
        clock = [0]
        waits = []

        class Barrier:
            def wait(self, timeout):
                waits.append(timeout)
                clock[0] += 100_000_000

        class Session:
            def invoke(self):
                clock[0] += 5_000_000
                return 'output'

            def correct(self, output):
                clock[0] += 50_000_000
                return output == 'output'

        windows = []
        with patch('aether_eval.worker.time.perf_counter_ns', side_effect=lambda: clock[0]):
            records = measure_batch(Session(), {'name': 'work'},
                                    {'warmup': 2, 'samples': 3, 'timeout_seconds': 10},
                                    'shared', 1, Barrier(), windows)
        self.assertEqual([(t, t + 5_000_000) for t in (210_000_000, 465_000_000, 720_000_000)], windows)
        self.assertEqual([5, 5, 5], [record['latency_ms'] for record in records])
        self.assertEqual([10] * 6, waits)
        self.assertEqual([0, 1, 2], [record['sample'] for record in records])
        self.assertTrue(all(record['round'] == 1 for record in records))

    def test_fast_checker_cannot_overlap_slow_invocation(self):
        active = threading.Event()
        release = threading.Event()
        overlap = []
        rendezvous = threading.Barrier(2)

        class PairBarrier:
            def wait(self, timeout):
                # The fast caller's post-measurement rendezvous releases the
                # slow invocation. No scheduler-dependent sleep is needed.
                if threading.current_thread().name == 'fast' and active.is_set():
                    release.set()
                return rendezvous.wait(timeout=timeout)

        class Session:
            def __init__(self, slow):
                self.slow = slow

            def invoke(self):
                if self.slow:
                    release.clear()
                    active.set()
                    if not release.wait(5):
                        raise AssertionError('Fast caller did not release slow invocation')
                    active.clear()
                elif not active.wait(5):
                    raise AssertionError('Slow invocation did not start')
                return self.slow

            def correct(self, output):
                if not self.slow and active.is_set():
                    overlap.append(True)
                    # Also release the unfixed implementation so the test
                    # reports the overlap rather than hanging at a barrier.
                    release.set()
                return output == self.slow

        def run(slow):
            threading.current_thread().name = 'slow' if slow else 'fast'
            return measure_batch(Session(slow), {'name': 'slow' if slow else 'fast'},
                                 {'warmup': 0, 'samples': 3, 'timeout_seconds': 10},
                                 'shared', 0, PairBarrier())

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            futures = [pool.submit(run, slow) for slow in (False, True)]
            records = [future.result(timeout=15) for future in futures]
        self.assertEqual([], overlap, 'Reference checking overlapped a timed invocation')
        self.assertEqual([3, 3], list(map(len, records)))
        self.assertTrue(all(record['latency_ms'] > 0 for batch in records for record in batch))
