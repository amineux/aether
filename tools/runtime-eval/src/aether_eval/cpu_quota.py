"""Capture visible Linux cgroup v2 CPU bandwidth, not CPU reservation."""
from fractions import Fraction
from pathlib import Path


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


def cpu_bandwidth(proc=Path('/proc/thread-self'), mount=Path('/sys/fs/cgroup')):
    """Snapshot the tightest visible cgroup v2 ratio for the calling thread.

    A cgroup namespace may conceal limits above the visible hierarchy.
    An unlimited result describes these visible levels only. Unknown layouts
    and missing data yield unavailable rather than an unbounded claim.
    """
    unavailable = {'status': 'unavailable', 'quota_us': None, 'period_us': None}
    try:
        if not _whole_hierarchy((proc / 'mountinfo').read_text(encoding='utf-8'), mount):
            return unavailable
        parts = _membership((proc / 'cgroup').read_text(encoding='utf-8'))
        if 'cpu' not in (mount / 'cgroup.controllers').read_text(encoding='utf-8').split():
            return unavailable
        leaf = mount.joinpath(*parts)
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
