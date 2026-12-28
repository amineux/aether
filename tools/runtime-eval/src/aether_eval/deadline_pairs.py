"""Audit matched solo/shared deadline observations from a trusted local CPU bundle."""
import argparse
import hashlib
import json
import pathlib
import sys

from .scenario import read_json, unique, validate
from .worker import validate_samples

OUTCOME = {
    (True, True): 'both_on_time',
    (True, False): 'solo_only_on_time',
    (False, True): 'shared_only_on_time',
    (False, False): 'neither_on_time',
}


def paired_deadlines(scenario, samples):
    """Join the identical workload/round/sample coordinates, regardless of order."""
    validate_samples(validate(scenario), samples)
    timings = {}
    for row in samples:
        latency = row['latency_ms']
        if type(latency) not in (int, float) or not 0 < latency <= sys.float_info.max:
            raise ValueError('Latency samples must be positive finite numbers')
        timings[row['workload'], row['round'], row['sample'], row['phase']] = latency
    workloads = {}
    for job in scenario['workloads']:
        if 'deadline_ms' not in job:
            continue
        name, deadline = job['name'], job['deadline_ms']
        total = dict.fromkeys(OUTCOME.values(), 0)
        by_round = []
        for round_number in range(scenario['rounds']):
            counts = dict.fromkeys(OUTCOME.values(), 0)
            for sample in range(scenario['samples']):
                cell = (name, round_number, sample)
                outcome = OUTCOME[timings[*cell, 'solo'] <= deadline,
                                  timings[*cell, 'shared'] <= deadline]
                counts[outcome] += 1
                total[outcome] += 1
            by_round.append({'round': round_number, **counts})
        workloads[name] = {'deadline_ms': deadline, 'pairs': sum(total.values()),
                           'totals': total, 'by_round': by_round}
    return workloads


def audit(bundle):
    result = read_json(bundle / 'result.json')
    if (not isinstance(result, dict) or result.get('schema') != 'aether-runtime-eval/v1'
            or result.get('adapter') != 'iree-cpu' or result.get('complete') is not True
            or type(result.get('passed')) is not bool or result.get('sample_file') != 'samples.json'):
        raise ValueError('Expected a complete aether-runtime-eval/v1 IREE CPU result')
    artifacts = read_json(bundle / 'artifacts.json')
    scenario_bytes = (bundle / 'scenario.json').read_bytes()
    if (not isinstance(artifacts, dict) or artifacts.get('schema') != 'aether-artifacts/v1'
            or not isinstance(artifacts.get('sha256'), dict)
            or artifacts['sha256'].get('scenario.json') != hashlib.sha256(scenario_bytes).hexdigest()):
        raise ValueError('Captured scenario digest is missing or does not match scenario.json')
    def reject_constant(token):
        raise ValueError(f'Invalid number: {token}')

    # Parse the checked bytes instead of reopening a potentially changed file.
    scenario = json.loads(scenario_bytes.decode('utf-8'), object_pairs_hook=unique,
                          parse_constant=reject_constant)
    samples = read_json(bundle / 'samples.json')
    return {
        'schema': 'aether-deadline-pairs/v1',
        'recorded_run_passed': result['passed'],
        'workloads': paired_deadlines(scenario, samples),
        'scope': ('Recorded host invocation latency only. Matching sample coordinates does not '
                  'prove causation, device concurrency, throughput or cost. '
                  'This audit does not authenticate the bundle or rerun correctness checks.'),
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('bundle', type=pathlib.Path, help='Complete local IREE CPU evaluation directory')
    args = parser.parse_args(argv)
    try:
        report = audit(args.bundle)
    except (OSError, ValueError, OverflowError) as exc:
        print(f'Deadline audit refused: {exc}', file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0


if __name__ == '__main__':
    sys.exit(main())
