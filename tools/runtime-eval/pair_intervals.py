"""Audit paired host intervals. Run with a CSV path or --self-test.

Header: round,pair,a_start_ns,a_end_ns,b_start_ns,b_end_ns
Use nonnegative integer timestamps from one monotonic clock. Each row
represents one independent pair. Sums are pair-time, not billed wall time.
"""
import argparse
import csv
import json
import unittest

FIELDS = "round,pair,a_start_ns,a_end_ns,b_start_ns,b_end_ns".split(",")


def audit(rows):
    seen = set()
    rounds = {}
    for line, row in enumerate(rows, 2):
        if len(row) != 6 or not all(s.strip() for s in row):
            raise ValueError(f"line {line}: expected six nonempty fields")
        group, pair, *times = (s.strip() for s in row)
        key = group, pair
        if key in seen:
            raise ValueError(f"line {line}: duplicate pair")
        seen.add(key)
        if any(not (s.isascii() and s.isdecimal()) for s in times):
            raise ValueError(f"line {line}: invalid timestamp")
        a, b, c, d = map(int, times)
        if b <= a or d <= c:
            raise ValueError(f"line {line}: invalid duration")
        common = max(0, min(b, d) - max(a, c))
        stats = rounds.setdefault(group, dict(pairs=0, positive=0,
                                              common_ns=0, union_ns=0))
        stats["pairs"] += 1
        stats["positive"] += int(common > 0)
        stats["common_ns"] += common
        stats["union_ns"] += b - a + d - c - common
    if not rounds:
        raise ValueError("no pairs")
    for stats in rounds.values():
        stats["positive_rate"] = stats["positive"] / stats["pairs"]
        stats["overlap_fraction"] = stats["common_ns"] / stats["union_ns"]
    return rounds


def read_csv(stream):
    rows = csv.reader(stream, strict=True)
    if next(rows, None) != FIELDS:
        raise ValueError("expected " + ",".join(FIELDS))
    return audit(rows)


class Tests(unittest.TestCase):
    def test_geometry(self):
        for c, d, common, union in [(9, 19, 1, 19), (10, 20, 0, 20),
                                     (11, 21, 0, 20), (2, 8, 6, 10),
                                     (0, 10, 10, 10)]:
            result = audit([["r", "p", "0", "10", str(c), str(d)]])["r"]
            self.assertEqual(result["overlap_fraction"], common / union)
            self.assertEqual(result["positive_rate"], int(common > 0))

    def test_weighting(self):
        rows = ["1,a,0,10,0,10", "1,b,0,1,1,2", "2,a,0,1,1,2"]
        result = read_csv([",".join(FIELDS)] + rows)
        self.assertEqual(result["1"]["overlap_fraction"], 10 / 12)
        self.assertEqual(result["2"]["positive_rate"], 0)

    def test_rejections(self):
        row = "1,a,0,1,2,3".split(",")
        for rows in ([], [row, row], [row[:-1]], [row[:-1] + ["2"]],
                     [row[:-1] + ["nan"]], [row[:-1] + ["-1"]]):
            with self.assertRaises(ValueError):
                audit(rows)
        with self.assertRaises(ValueError):
            read_csv(["wrong"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--self-test", action="store_true")
    source.add_argument("path", nargs="?")
    args = parser.parse_args()
    if args.self_test:
        unittest.main(argv=[__file__])
    else:
        try:
            with open(args.path, newline="", encoding="utf-8") as stream:
                print(json.dumps(read_csv(stream), indent=2, sort_keys=True))
        except (ValueError, OSError, csv.Error) as error:
            parser.error(str(error))
