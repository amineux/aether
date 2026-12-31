"""Capture CPU bandwidth and throttling evidence from visible Linux cgroups."""
import os
from fractions import Fraction
from pathlib import Path

_THROTTLE_COUNTERS = ('nr_periods', 'nr_throttled', 'throttled_usec')


def _whole_hierarchy(mountinfo, mount):
    # Only accept the conventional mount with the visible hierarchy rooted
    # at "/". A bind-mounted subtree or overmount can hide a limit.
    mounts = []
    for line in mountinfo.splitlines():
        before, separator, after = line.partition(' - ')
        fields, filesystem = before.split(), after.split()
        if not separator or len(fields) < 6 or len(filesystem) != 3:
            raise ValueError('Malformed mountinfo')
        if fields[4] == str(mount):
            mounts.append((fields[3], filesystem[0]))
        elif fields[4].startswith(str(mount) + '/'):
            # Conservatively refuse nested mounts rather than interpreting
            # data that may not belong to this controller.
            return False
    return mounts == [('/', 'cgroup2')]


def _membership(text):
    unified = []
    for line in text.splitlines():
        hierarchy, controllers, path = line.split(':', 2)
        if hierarchy == '0' and not controllers:
            unified.append(path)
        elif 'cpu' in controllers.split(','):
            raise ValueError('CPU controller is not unified')
    if len(unified) != 1 or not unified[0].startswith('/'):
        raise ValueError('Missing or ambiguous unified cgroup')
    if unified[0] == '/':
        return []
    parts = unified[0][1:].split('/')
    if any(part in ('', '.', '..') or '\\' in part or '\0' in part for part in parts):
        raise ValueError('Invalid unified cgroup path')
    return parts


def _parse_cpu_max(text):
    quota, period = text.split()

    def positive(token):
        if not token.isascii() or not token.isdecimal() or int(token) <= 0:
            raise ValueError('CPU bandwidth values must be positive decimal integers')
        return int(token)

    period_us = positive(period)
    return None if quota == 'max' else (positive(quota), period_us)


def _cpu_leaf(proc, mount):
    if not _whole_hierarchy((proc / 'mountinfo').read_text(encoding='utf-8'), mount):
        raise ValueError('Unsupported cgroup mount layout')
    parts = _membership((proc / 'cgroup').read_text(encoding='utf-8'))
    if 'cpu' not in (mount / 'cgroup.controllers').read_text(encoding='utf-8').split():
        raise ValueError('CPU controller unavailable')
    return mount.joinpath(*parts)


def cpu_bandwidth(proc=Path('/proc/thread-self'), mount=Path('/sys/fs/cgroup')):
    """Snapshot the tightest visible cgroup v2 ratio for the calling thread.

    A cgroup namespace may conceal limits above the visible hierarchy.
    An unlimited result describes these visible levels only. Unknown layouts
    and missing data yield unavailable rather than an unbounded claim.
    """
    unavailable = {'status': 'unavailable', 'quota_us': None, 'period_us': None}
    try:
        leaf = _cpu_leaf(proc, mount)
        # The actual hierarchy root lacks cpu.max; a namespaced view can
        # expose a nonroot cgroup as the apparent root with its own cpu.max.
        try:
            root = _parse_cpu_max((mount / 'cpu.max').read_text(encoding='utf-8'))
        except FileNotFoundError:
            root = None
        limits = [root] if root is not None else []
        while leaf != mount:
            limit = _parse_cpu_max((leaf / 'cpu.max').read_text(encoding='utf-8'))
            if limit is not None:
                limits.append(limit)
            leaf = leaf.parent
    except (OSError, ValueError):
        return unavailable
    if not limits:
        return {'status': 'unlimited', 'quota_us': None, 'period_us': None}
    quota_us, period_us = min(limits, key=lambda pair: Fraction(*pair))
    return {'status': 'limited', 'quota_us': quota_us, 'period_us': period_us}


def throttle_snapshot(proc=Path('/proc/thread-self'), mount=Path('/sys/fs/cgroup')):
    """Read the caller's leaf cpu.stat; hold the identity only in memory."""
    try:
        leaf = _cpu_leaf(proc, mount)
        with (leaf / 'cpu.stat').open(encoding='utf-8') as stream:
            identity = os.fstat(stream.fileno())
            counters = {}
            for line in stream:
                fields = line.split()
                if not fields or fields[0] not in _THROTTLE_COUNTERS:
                    continue
                key, value = fields
                if key in counters or not value.isascii() or not value.isdecimal():
                    return None
                counters[key] = int(value)
        if counters.keys() == set(_THROTTLE_COUNTERS):
            return (leaf, identity.st_dev, identity.st_ino), counters
    except (OSError, ValueError):
        pass
    return None


def throttle_delta(before, after):
    """Describe group-wide changes across the worker, including compilation.

    Other group activity can contribute. Zero deltas do not exclude hidden
    ancestor throttling. The snapshots do not track worker migration.
    """
    evidence = {'status': 'unavailable', 'scope': 'caller_leaf_cgroup_whole_worker',
                'deltas': None}
    if before is not None and after is not None and before[0] == after[0]:
        deltas = {key: after[1][key] - before[1][key] for key in _THROTTLE_COUNTERS}
        if all(delta >= 0 for delta in deltas.values()):
            evidence.update(status='observed', deltas=deltas)
    return evidence
