"""Compare deadline counts in two complete, trusted local IREE CPU bundles."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import sys

from .deadline_pairs import audit
from .scenario import read_json, validate

_BUILD_FIELDS = ('toolkit_version', 'python', 'platform', 'machine')
_PACKAGES = {'iree-base-compiler', 'iree-base-runtime', 'numpy'}


def _artifact_digests(bundle):
    scenario = validate(read_json(bundle / 'scenario.json'))
    manifest = read_json(bundle / 'artifacts.json')
    names = {'scenario.json'} | {
        f'artifacts/{job["name"]}.{extension}'
        for job in scenario['workloads'] for extension in ('mlir', 'vmfb', 'npz')
    }
    if (not isinstance(manifest, dict) or manifest.get('schema') != 'aether-artifacts/v1'
            or not isinstance(manifest.get('sha256'), dict) or set(manifest['sha256']) != names):
        raise ValueError('Incomplete or unsupported artifact manifest')
    hashes = manifest['sha256']
    for name in sorted(names):
        path = bundle / name
        if not path.is_file() or path.is_symlink():
            raise ValueError(f'Missing or invalid artifact: {name}')
        with path.open('rb') as stream:
            if hashlib.file_digest(stream, 'sha256').hexdigest() != hashes[name]:
                raise ValueError(f'Artifact digest does not match: {name}')
    return hashes


def _provenance(result):
    def present(value):
        return isinstance(value, str) and bool(value.strip())

    env = result.get('environment')
    if not isinstance(env, dict) or not all(present(env.get(key)) for key in _BUILD_FIELDS):
        raise ValueError('Missing runtime or platform provenance')
    packages = env.get('packages')
    if (not isinstance(packages, dict) or not _PACKAGES <= packages.keys()
            or not all(present(value) for value in packages.values())):
        raise ValueError('Missing runtime package versions')
    source = env.get('source')
    commit = source.get('commit') if isinstance(source, dict) else None
    if (not isinstance(commit, str) or not re.fullmatch(r'[0-9a-f]{40}', commit)
            or source.get('changes') != ''):
        raise ValueError('A recorded clean source commit is required')
    affinity = env.get('cpu_affinity_ids')
    if (not isinstance(affinity, list) or not affinity
            or any(type(cpu) is not int or cpu < 0 for cpu in affinity)
            or len(set(affinity)) != len(affinity)):
        raise ValueError('A recorded nonempty CPU affinity is required')
    return {key: env[key] for key in _BUILD_FIELDS} | {
        'packages': packages, 'source_commit': commit, 'cpu_affinity_ids': sorted(affinity),
    }


def _status(record, allowed):
    value = record.get('status') if isinstance(record, dict) else None
    return value if value in allowed else 'unavailable'


def _recorded_outcome(result, checked):
    bandwidth = result['environment'].get('cpu_bandwidth')
    throttle = result.get('cpu_throttling')
    overlap = result.get('host_overlap')
    summary = result.get('summary', {})
    gates = ('passed', 'failed', 'not_requested')
    bandwidth_status = _status(bandwidth, ('limited', 'unlimited', 'unavailable'))
    quota = {key: bandwidth.get(key) for key in ('quota_us', 'period_us')} if bandwidth_status == 'limited' else {}
    if quota and any(type(value) is not int or value <= 0 for value in quota.values()):
        bandwidth_status, quota = 'unavailable', {}
    throttle_status = _status(throttle, ('observed', 'unavailable'))
    deltas = throttle.get('deltas') if throttle_status == 'observed' else None
    counters = {'nr_periods', 'nr_throttled', 'throttled_usec'}
    if throttle_status == 'observed' and (
            not isinstance(deltas, dict) or set(deltas) != counters
            or any(type(value) is not int or value < 0 for value in deltas.values())):
        throttle_status, deltas = 'unavailable', None
    return {
        'passed': checked['recorded_run_passed'],
        'overlap_gate': _status(overlap.get('gate') if isinstance(overlap, dict) else None, gates),
        'workload_gates': {
            name: {gate: _status(row.get(gate), gates) for gate in ('latency_gate', 'deadline_gate')}
            for name, row in (summary.items() if isinstance(summary, dict) else ())
            if isinstance(row, dict)
        },
        'cpu_bandwidth': {'status': bandwidth_status, **quota},
        'cpu_throttling': {'status': throttle_status, 'deltas': deltas},
    }


def compare(baseline, candidate):
    """Refuse unlike recorded inputs or provenance; count observed deadlines only."""
    def load(bundle):
        checked = audit(bundle)
        result = read_json(bundle / 'result.json')
        return _artifact_digests(bundle), _provenance(result), _recorded_outcome(result, checked), checked

    hashes, provenance, base_outcome, base = load(baseline)
    other_hashes, other_provenance, candidate_outcome, trial = load(candidate)
    if hashes != other_hashes:
        raise ValueError('Scenario or replay artifact digests differ')
    if provenance != other_provenance:
        raise ValueError('Runtime, platform, source commit or CPU affinity differ')
    if not base['workloads']:
        raise ValueError('At least one workload must have a deadline')

    def on_time(record):
        counts = record['totals']
        return {phase: counts['both_on_time'] + counts[f'{phase}_only_on_time']
                for phase in ('solo', 'shared')}

    workloads = {}
    for name, original in base['workloads'].items():
        left, right = on_time(original), on_time(trial['workloads'][name])
        workloads[name] = {
            'deadline_ms': original['deadline_ms'], 'observations_per_phase': original['pairs'],
            'baseline_on_time': left, 'candidate_on_time': right,
            'delta_on_time': {phase: right[phase] - left[phase] for phase in left},
        }
    return {
        'schema': 'aether-run-comparison/v1', 'scenario_sha256': hashes['scenario.json'],
        'recorded_match': provenance,
        'baseline': base_outcome, 'candidate': candidate_outcome, 'workloads': workloads,
        'scope': ('Descriptive host invocation counts from trusted bundles; correctness is not rerun. '
                  'Matching records do not identify the same host or control other load. '
                  'Quota and throttle status are recorded, not proof of cause or device performance.'),
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('baseline', type=Path)
    parser.add_argument('candidate', type=Path)
    args = parser.parse_args(argv)
    try:
        report = compare(args.baseline, args.candidate)
    except (OSError, ValueError, OverflowError) as exc:
        print(f'Run comparison refused: {exc}', file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2, allow_nan=False))
    return 0


if __name__ == '__main__':
    sys.exit(main())
