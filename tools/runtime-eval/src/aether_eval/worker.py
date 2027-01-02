"""Bounded child process: compile/load, verify, measure and checkpoint."""
import concurrent.futures
import math
import pathlib
import random
import sys
import threading
import time

from .common import digest, environment, write_json
from .scenario import read_json, validate

LIMITS = [
    'CPU workloads through the real IREE runtime; no GPU/NPU hardware measurements.',
    'Two runtime contexts share one CPU device in one process; no tenant security boundary.',
    'Aether kernel and IreeHalCmd are not on this execution path.',
    'Generated image preprocessing and matrix projection inputs; no pretrained camera or embedding model.',
    'Host invocation latency includes transfers and output materialization; excludes compilation and correctness checks.',
    'Concurrent host requests do not prove simultaneous device execution. Timing varies with host load.',
]


def stats(values):
    if not values or any(type(x) not in (int, float) or not math.isfinite(x) or x <= 0 for x in values):
        raise ValueError('Latency samples must be positive finite values')
    ordered = sorted(values)
    return {'count': len(values), 'min_ms': ordered[0], 'max_ms': ordered[-1],
            'mean_ms': sum(values) / len(values), 'p95_ms': ordered[math.ceil(.95 * len(values))-1]}


def validate_samples(scenario, samples):
    """Require one record for every workload/phase/round/sample cell.

    Aggregate counts alone let duplicates hide missing measurements and let
    unrecognized records disappear from the report. Order is unconstrained:
    shared-worker completion and randomized phase order legitimately vary it.
    """
    names = {job['name'] for job in scenario['workloads']}
    expected = len(names) * 2 * scenario['rounds'] * scenario['samples']
    if not isinstance(samples, list) or len(samples) != expected:
        raise ValueError(f'Expected exactly {expected} measurement records')
    fields = {'workload', 'phase', 'round', 'sample', 'latency_ms'}
    seen = set()
    for record in samples:
        if not isinstance(record, dict) or set(record) != fields:
            raise ValueError('Invalid measurement record fields')
        name, phase = record['workload'], record['phase']
        if type(name) is not str or name not in names or phase not in ('solo', 'shared'):
            raise ValueError('Unknown measurement workload or phase')
        for key, limit in [('round', scenario['rounds']), ('sample', scenario['samples'])]:
            if type(record[key]) is not int or not 0 <= record[key] < limit:
                raise ValueError(f'Invalid measurement {key}')
        identity = (name, phase, record['round'], record['sample'])
        if identity in seen:
            raise ValueError('Duplicate measurement identity')
        seen.add(identity)


def summarize(scenario, samples):
    validate_samples(validate(scenario), samples)
    summary = {}
    for job in scenario['workloads']:
        name = job['name']
        phases = {p: [s['latency_ms'] for s in samples if s['workload'] == name and s['phase'] == p]
                  for p in ('solo', 'shared')}
        expected = scenario['samples'] * scenario['rounds']
        if any(len(v) != expected for v in phases.values()):
            raise ValueError(f'Missing measurement samples for {name}')
        values = {p: stats(v) for p, v in phases.items()}
        values['p95_slowdown'] = values['shared']['p95_ms'] / values['solo']['p95_ms']
        values['per_round_p95_slowdown'] = [
            stats([s['latency_ms'] for s in samples if s['workload'] == name and s['phase'] == 'shared' and s['round'] == r])['p95_ms'] /
            stats([s['latency_ms'] for s in samples if s['workload'] == name and s['phase'] == 'solo' and s['round'] == r])['p95_ms']
            for r in range(scenario['rounds'])]
        if 'deadline_ms' in job:
            values['deadline_ms'] = job['deadline_ms']
            values['deadline_misses'] = {p: sum(v > job['deadline_ms'] for v in vals) for p, vals in phases.items()}
            rate = values['deadline_misses']['shared'] / values['shared']['count']
            maximum = job.get('max_deadline_miss_rate')
            values['deadline_gate'] = {
                'status': 'not_requested' if maximum is None else ('passed' if rate <= maximum else 'failed'),
                'max_deadline_miss_rate': maximum, 'shared_miss_rate': rate,
            }
        threshold = scenario.get('max_p95_slowdown')
        values['latency_gate'] = {'status': 'not_requested' if threshold is None else
                                  ('passed' if values['p95_slowdown'] <= threshold else 'failed'),
                                  'max_p95_slowdown': threshold}
        summary[name] = values
    return summary


def overlap_ns(left, right):
    """Intersect paired host intervals in sample order; touching is not overlap."""
    return [max(0, min(b, d) - max(a, c))
            for (a, b), (c, d) in zip(left, right, strict=True)]


OVERLAP_BUCKETS = ('0%', '(0%, 50%]', '(50%, 100%]')
HIGH_OVERLAP_BUCKET = '(50%, 100%]'
LOW_OVERLAP_BUCKET = '0%'


def overlap_ratio(window, peer):
    """Share of this call's duration that intersects the peer window, in [0, 1].

    Uses the same monotonic endpoints already captured for latency. Zero-duration
    or inverted windows contribute 0.0 so a missing interval cannot inflate overlap.
    """
    start, end = window
    duration = end - start
    if duration <= 0:
        return 0.0
    overlap = max(0, min(end, peer[1]) - max(start, peer[0]))
    return min(1.0, overlap / duration)


def overlap_bucket(ratio):
    if ratio <= 0:
        return '0%'
    if ratio <= 0.5:
        return '(0%, 50%]'
    return '(50%, 100%]'


def nearest_rank(values, percentile):
    ordered = sorted(values)
    return ordered[math.ceil(percentile * len(ordered)) - 1]


def bucket_latency_stats(values):
    """Nearest-rank p50/p95 for one overlap bucket; empty buckets stay descriptive."""
    positive = [x for x in values if type(x) in (int, float) and math.isfinite(x) and x > 0]
    result = {'count': len(values), 'p50_ms': None, 'p95_ms': None,
              'min_ms': None, 'max_ms': None, 'mean_ms': None}
    if not positive:
        return result
    summary = stats(positive)
    result.update(summary)
    result['count'] = len(values)
    result['p50_ms'] = nearest_rank(positive, .50)
    return result


def _validate_windows(scenario, windows):
    jobs = scenario['workloads']
    samples = scenario['samples']
    if not isinstance(windows, list) or len(windows) != scenario['rounds']:
        raise ValueError('Missing or extra host timing windows')
    for row in windows:
        if not isinstance(row, (list, tuple)) or len(row) != len(jobs):
            raise ValueError('Each round needs paired host timing windows')
        for series in row:
            if not isinstance(series, list) or len(series) != samples:
                raise ValueError('Missing or extra host timing windows')
            for window in series:
                if (not isinstance(window, (list, tuple)) or len(window) != 2
                        or any(type(x) is not int for x in window) or window[1] < window[0]):
                    raise ValueError('Host timing windows must be integer [start, end] pairs')


def summarize_tail_attribution(scenario, windows):
    """Bucket shared-call latency by per-call host overlap; no extra timed work."""
    _validate_windows(scenario, windows)
    jobs = scenario['workloads']
    ratios = {job['name']: [] for job in jobs}
    latencies = {job['name']: {bucket: [] for bucket in OVERLAP_BUCKETS} for job in jobs}
    for row in windows:
        paired = list(zip(row[0], row[1], strict=True))
        for index, job in enumerate(jobs):
            round_ratios = []
            for left, right in paired:
                window, peer = (left, right) if index == 0 else (right, left)
                ratio = overlap_ratio(window, peer)
                round_ratios.append(ratio)
                latencies[job['name']][overlap_bucket(ratio)].append((window[1] - window[0]) / 1e6)
            ratios[job['name']].append(round_ratios)
    by_workload = {}
    for job in jobs:
        name = job['name']
        buckets = {bucket: bucket_latency_stats(latencies[name][bucket]) for bucket in OVERLAP_BUCKETS}
        high, low = buckets[HIGH_OVERLAP_BUCKET], buckets[LOW_OVERLAP_BUCKET]
        comparable = high['p50_ms'] is not None and low['p50_ms'] is not None
        by_workload[name] = {
            'buckets': buckets,
            'high_vs_low': {
                'high_bucket': HIGH_OVERLAP_BUCKET,
                'low_bucket': LOW_OVERLAP_BUCKET,
                'high_count': high['count'],
                'low_count': low['count'],
                'p50_delta_ms': (high['p50_ms'] - low['p50_ms']) if comparable else None,
                'p95_delta_ms': (high['p95_ms'] - low['p95_ms']) if comparable else None,
            },
        }
    return {
        'method': 'nearest rank',
        'ratio': 'overlap_ns / call_duration_ns',
        'buckets': list(OVERLAP_BUCKETS),
        'high_overlap_bucket': HIGH_OVERLAP_BUCKET,
        'low_overlap_bucket': LOW_OVERLAP_BUCKET,
        'by_round_ratio': ratios,
        'by_workload': by_workload,
        'evidence': 'host-observed concurrency',
        'hardware_isolation_proof': False,
    }


def summarize_overlap(scenario, overlaps, windows=None):
    samples = scenario['samples']
    if len(overlaps) != scenario['rounds'] or any(len(row) != samples for row in overlaps):
        raise ValueError('Missing or extra host overlap measurements')
    counts = [sum(ns > 0 for ns in row) for row in overlaps]
    minimum = scenario.get('min_host_overlap_rate')
    worst_rate = min(counts) / samples
    summary = {
        'pairs': len(counts) * samples,
        'overlapping_pairs': sum(counts),
        'by_round_ns': overlaps,
        'gate': {
            'status': ('not_requested' if minimum is None else
                       ('passed' if worst_rate >= minimum else 'failed')),
            'min_host_overlap_rate': minimum,
            'worst_round_rate': worst_rate,
        },
    }
    if windows is not None:
        attribution = summarize_tail_attribution(scenario, windows)
        summary['by_round_ratio'] = attribution['by_round_ratio']
        summary['tail_attribution'] = attribution
    return summary


def measure_batch(session, job, scenario, phase, round_number, barrier=None, windows=None):
    """Time invocations without overlapping either caller's reference checks."""
    for _ in range(scenario['warmup']):
        if not session.correct(session.invoke()):
            raise ValueError(f'Warmup correctness failed: {job["name"]}')
    local = []
    for sample in range(scenario['samples']):
        if barrier:
            barrier.wait(timeout=min(30, scenario['timeout_seconds']))
        start = time.perf_counter_ns()
        result = session.invoke()
        end = time.perf_counter_ns()
        if barrier:
            # Both timed calls must finish before either NumPy reference
            # check runs. The wait itself stays outside the latency clock.
            barrier.wait(timeout=min(30, scenario['timeout_seconds']))
        if not session.correct(result):
            raise ValueError(f'Measured correctness failed: {job["name"]}')
        if windows is not None:
            windows.append((start, end))
        local.append({'workload': job['name'], 'phase': phase, 'round': round_number,
                      'sample': sample, 'latency_ms': (end - start) / 1e6})
    return local


def execute(output, replay=False):
    from .iree_cpu import Session, make_config, prepare
    scenario = validate(read_json(output / 'scenario.json'))
    jobs = scenario['workloads']
    artifacts = output / 'artifacts'
    artifacts.mkdir(exist_ok=True)
    if not replay:
        for i, job in enumerate(jobs):
            prepare(job, scenario['seed'] + i, artifacts)
    checksums = {'scenario.json': digest(output / 'scenario.json')}
    for job in jobs:
        for ext in ('mlir', 'vmfb', 'npz'):
            path = artifacts / f'{job["name"]}.{ext}'
            checksums[path.relative_to(output).as_posix()] = digest(path)
    write_json(output / 'artifacts.json', {'schema': 'aether-artifacts/v1', 'sha256': checksums})
    config = make_config()
    sessions = [Session(job, artifacts, config) for job in jobs]
    checks = []
    for job, session in zip(jobs, sessions):
        checks.append({'workload': job['name'], 'check': 'numerical_correctness', 'passed': session.correct(session.invoke())})
        refusal = session.reject_bad_shape()
        checks.append({'workload': job['name'], 'check': 'invalid_shape_rejected', **refusal})
        checks.append({'workload': job['name'], 'check': 'valid_request_after_rejection', 'passed': session.correct(session.invoke())})
    samples = []
    rng = random.Random(scenario['seed'])
    orders = []
    overlaps = []
    shared_windows = []
    for round_number in range(scenario['rounds']):
        phases = ['solo', 'shared']
        rng.shuffle(phases)
        orders.append(phases)
        for phase in phases:
            if phase == 'solo':
                indexes = [0, 1]
                rng.shuffle(indexes)
                for index in indexes:
                    samples.extend(measure_batch(sessions[index], jobs[index], scenario, phase, round_number))
            else:
                barrier = threading.Barrier(2)
                windows = [[], []]
                with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                    futures = [pool.submit(measure_batch, sessions[i], jobs[i], scenario, phase,
                                           round_number, barrier, windows[i]) for i in (0, 1)]
                    for future in futures:
                        samples.extend(future.result())
                overlaps.append(overlap_ns(*windows))
                shared_windows.append([list(windows[0]), list(windows[1])])
            write_json(output / 'samples.json', samples)
    summary = summarize(scenario, samples)
    host_overlap = summarize_overlap(scenario, overlaps, shared_windows)
    passed = host_overlap['gate']['status'] != 'failed' and all(c['passed'] for c in checks) and all(
        v['latency_gate']['status'] != 'failed' and v.get('deadline_gate', {}).get('status') != 'failed'
        for v in summary.values())
    result = {'schema': 'aether-runtime-eval/v1', 'complete': True, 'passed': passed,
              'adapter': 'iree-cpu', 'environment': environment(), 'phase_order': orders,
              'checks': checks, 'summary': summary, 'limitations': LIMITS,
              'host_overlap': host_overlap,
              'hardware_isolation': {'status': 'unsupported'},
              'kernel_policy_enforcement': {'status': 'unsupported'},
              'replay': replay, 'sample_file': 'samples.json', 'percentile_method': 'nearest rank'}
    write_json(output / 'result.json', result)
    return 0 if passed else 1


if __name__ == '__main__':
    sys.exit(execute(pathlib.Path(sys.argv[1]), '--replay' in sys.argv[2:]))
