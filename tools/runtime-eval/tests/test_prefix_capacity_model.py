"""Finite-capacity prefix replay stays deterministic and overlap-aware."""
import importlib.util
import io
import json
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

TOOL = Path(__file__).resolve().parents[1] / "prefix_capacity_model.py"
SPEC = importlib.util.spec_from_file_location("prefix_capacity_model", TOOL)
pcm = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(pcm)


def requests_from(rows):
    return [pcm.parse_request(row, index) for index, row in enumerate(rows)]


class PrefixCapacityModelTests(unittest.TestCase):
    def test_default_cli_json_is_stable(self):
        first = io.StringIO()
        second = io.StringIO()
        with redirect_stdout(first):
            self.assertEqual(0, pcm.main([]))
        with redirect_stdout(second):
            self.assertEqual(0, pcm.main([]))
        self.assertEqual(first.getvalue(), second.getvalue())
        report = json.loads(first.getvalue())
        self.assertEqual(7, report["source"]["seed"])
        self.assertEqual("synthetic", report["source"]["kind"])
        self.assertEqual(pcm.SYNTHETIC_REQUESTS, report["requests"])
        self.assertEqual(["lru", "fifo"], report["policies"])
        self.assertEqual(list(pcm.DEFAULT_CAPACITIES), report["capacities"])
        self.assertEqual(len(pcm.POLICIES) * len(pcm.DEFAULT_CAPACITIES), len(report["results"]))
        encoded = json.dumps(report, indent=2, sort_keys=True) + "\n"
        self.assertEqual(encoded, first.getvalue())

    def test_overlap_and_sequential_savings_are_split(self):
        rows = pcm.generate_synthetic_trace(pcm.DEFAULT_SEED)[:3]
        result = pcm.replay(requests_from(rows), capacity=8, policy="lru")
        # Request 0 fills prefix A. Request 1 arrives while request 0 is live.
        # Request 2 arrives after both earlier lifetimes have ended.
        self.assertEqual(4 * pcm.BLOCK_TOKENS, result["overlap_prefill_tokens_saved"])
        self.assertEqual(3 * pcm.BLOCK_TOKENS, result["sequential_prefill_tokens_saved"])
        self.assertEqual(7 * pcm.BLOCK_TOKENS, result["prefill_tokens_saved"])
        self.assertEqual(1, result["requests_with_overlap_hits"])
        self.assertEqual(1, result["requests_with_sequential_hits_only"])
        self.assertEqual(0, result["evictions"])

    def test_touching_lifetimes_are_sequential(self):
        rows = [
            {"timestamp": 0, "input_length": 512, "output_length": 10, "hash_ids": [1]},
            {"timestamp": 10, "input_length": 512, "output_length": 4, "hash_ids": [1]},
        ]
        result = pcm.replay(requests_from(rows), capacity=2, policy="lru")
        self.assertEqual(0, result["overlap_prefill_tokens_saved"])
        self.assertEqual(pcm.BLOCK_TOKENS, result["sequential_prefill_tokens_saved"])

    def test_first_miss_stops_later_prefix_hits(self):
        rows = [
            {"timestamp": 0, "input_length": 1536, "output_length": 2, "hash_ids": [1, 2, 3]},
            {"timestamp": 10, "input_length": 1536, "output_length": 2, "hash_ids": [1, 9, 3]},
        ]
        result = pcm.replay(requests_from(rows), capacity=8, policy="lru")
        # Second request hits block 1, misses 9, and cannot claim later block 3.
        self.assertEqual(1, result["hit_blocks"])
        self.assertEqual(5, result["miss_blocks"])
        self.assertEqual(pcm.BLOCK_TOKENS, result["prefill_tokens_saved"])

    def test_partial_suffix_tokens_are_never_saved(self):
        rows = [
            {"timestamp": 0, "input_length": 600, "output_length": 2, "hash_ids": [1]},
            {"timestamp": 10, "input_length": 600, "output_length": 2, "hash_ids": [1]},
        ]
        result = pcm.replay(requests_from(rows), capacity=2, policy="lru")
        self.assertEqual(176, result["suffix_tokens"])
        self.assertEqual(pcm.BLOCK_TOKENS, result["prefill_tokens_saved"])
        self.assertEqual(1200, result["prefill_tokens"])

    def test_small_capacity_evicts_and_saves_fewer_tokens(self):
        requests = pcm.synthetic_requests(pcm.DEFAULT_SEED)
        small = pcm.replay(requests, capacity=4, policy="lru")
        large = pcm.replay(requests, capacity=64, policy="lru")
        self.assertGreater(small["evictions"], 0)
        self.assertEqual(0, large["evictions"])
        self.assertLess(small["prefill_tokens_saved"], large["prefill_tokens_saved"])
        self.assertLessEqual(small["peak_resident_blocks"], 4)
        self.assertLessEqual(large["peak_resident_blocks"], 64)

    def test_lru_and_fifo_can_choose_different_victims(self):
        rows = [
            {"timestamp": 0, "input_length": 512, "output_length": 1, "hash_ids": [1]},
            {"timestamp": 2, "input_length": 512, "output_length": 1, "hash_ids": [2]},
            {"timestamp": 4, "input_length": 512, "output_length": 1, "hash_ids": [1]},
            {"timestamp": 6, "input_length": 512, "output_length": 1, "hash_ids": [3]},
            {"timestamp": 8, "input_length": 512, "output_length": 1, "hash_ids": [1]},
            {"timestamp": 10, "input_length": 512, "output_length": 1, "hash_ids": [2]},
        ]
        requests = requests_from(rows)
        lru = pcm.replay(requests, capacity=2, policy="lru")
        fifo = pcm.replay(requests, capacity=2, policy="fifo")
        self.assertNotEqual(lru["hit_blocks"], fifo["hit_blocks"])
        self.assertGreater(lru["hit_blocks"], fifo["hit_blocks"])

    def test_in_flight_blocks_are_not_evicted(self):
        rows = [
            {"timestamp": 0, "input_length": 1024, "output_length": 20, "hash_ids": [1, 2]},
            {"timestamp": 1, "input_length": 512, "output_length": 2, "hash_ids": [3]},
            {"timestamp": 2, "input_length": 1024, "output_length": 2, "hash_ids": [1, 2]},
        ]
        result = pcm.replay(requests_from(rows), capacity=2, policy="lru")
        self.assertEqual(2, result["hit_blocks"])
        self.assertGreaterEqual(result["uncached_inserts"], 1)
        self.assertEqual(0, result["evictions"])
        self.assertEqual(2, result["peak_pinned_blocks"])

    def test_capacity_zero_saves_nothing(self):
        result = pcm.replay(pcm.synthetic_requests(), capacity=0, policy="lru")
        self.assertEqual(0, result["hit_blocks"])
        self.assertEqual(0, result["prefill_tokens_saved"])
        self.assertEqual(0, result["peak_resident_blocks"])
        self.assertGreater(result["uncached_inserts"], 0)

    def test_jsonl_loader_accepts_public_trace_fields(self):
        rows = pcm.generate_synthetic_trace(3)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace.jsonl"
            path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
            loaded = pcm.load_jsonl(path)
        self.assertEqual(len(rows), len(loaded))
        replayed = pcm.replay(loaded, capacity=8, policy="fifo")
        direct = pcm.replay(requests_from(rows), capacity=8, policy="fifo")
        self.assertEqual(direct, replayed)

    def test_invalid_rows_are_rejected(self):
        with self.assertRaises(pcm.TraceError):
            pcm.parse_request({"timestamp": 0, "input_length": 512, "output_length": 1}, 0)
        with self.assertRaises(pcm.TraceError):
            pcm.parse_request({
                "timestamp": 0, "input_length": 512, "output_length": 1, "hash_ids": ["1"],
            }, 0)
        with self.assertRaises(pcm.TraceError):
            pcm.parse_capacities("4,x")
        with self.assertRaises(pcm.TraceError):
            pcm.replay([], capacity=-1, policy="lru")

    def test_seed_changes_only_the_filler_suffix(self):
        left = pcm.generate_synthetic_trace(7)
        right = pcm.generate_synthetic_trace(8)
        self.assertEqual(left[:10], right[:10])
        self.assertNotEqual(left[10:-2], right[10:-2])
        self.assertEqual(left[-2:], right[-2:])

    def test_cli_reads_a_trace_path(self):
        rows = pcm.generate_synthetic_trace(1)[:4]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "trace.jsonl"
            path.write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")
            output = io.StringIO()
            with redirect_stdout(output):
                code = pcm.main(["--trace", str(path), "--policy", "lru", "--capacities", "2,4"])
        self.assertEqual(0, code)
        report = json.loads(output.getvalue())
        self.assertEqual("jsonl", report["source"]["kind"])
        self.assertEqual([2, 4], report["capacities"])
        self.assertEqual(["lru"], report["policies"])
        self.assertEqual(2, len(report["results"]))


if __name__ == "__main__":
    unittest.main()
