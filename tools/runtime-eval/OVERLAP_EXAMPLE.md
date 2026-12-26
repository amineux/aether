# When 90% host overlap fails an 80% gate

These are illustrative counts, not measurements. Set `"min_host_overlap_rate": 0.8` in the scenario from the [first run guide](README.md#first-run-linux-x86_64-python-312). Each round below contains ten shared pairs.

| Case | Round 1 | Round 2 | Round 3 | Pooled | Weakest round | Overlap gate |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| A | 10 | 10 | 7 | 27/30 | 70% | Fail |
| B | 10 | 9 | 8 | 27/30 | 80% | Pass |

Count positive entries in each row of `host_overlap.by_round_ns` in `result.json`. Divide by the number of pairs in that row. A zero means the timed calls were disjoint or only touched. Even one nanosecond of intersection counts.

In A, inspect the third round before interpreting shared latency. Keep the original report when replaying. Replay measures fresh intervals and can yield a different verdict. In B, check correctness and any latency or deadline gates separately.

Host intervals alone cannot establish device concurrency. For that claim, collect device timestamps for both workloads on a common timebase.
