#!/usr/bin/env python3
"""Reject reserved private paths in the Git index or an outgoing commit range.

This is a path guard, not a secret scanner or an IP classification system.
It prints paths only; it never uploads or prints file contents.
"""
import argparse
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
PRIVATE_PARTS = frozenset({
    '.private', 'private', 'aether-private', 'proprietary', 'confidential',
    'customer-data', 'inventions',
})


def private_path(path):
    parts = path.replace('\\', '/').casefold().split('/')
    return any(part in PRIVATE_PARTS or part == '.env' or part.startswith('.env.')
               for part in parts)


def git(repo, *args):
    return subprocess.check_output(['git', *args], cwd=repo, stderr=subprocess.PIPE)


def violations(repo, base=None):
    """Check every indexed path, or every tree in base..HEAD (including deletions)."""
    sources = [('index', None)]
    if base is not None:
        # Fail closed for an invalid base and require it to be an ancestor.
        git(repo, 'merge-base', '--is-ancestor', base, 'HEAD')
        commits = git(repo, 'rev-list', '--reverse', f'{base}..HEAD').decode().splitlines()
        sources = [(commit, commit) for commit in commits]
    found = []
    for label, revision in sources:
        paths = (git(repo, 'ls-files', '--cached', '-z') if revision is None else
                 git(repo, 'ls-tree', '-r', '-z', '--name-only', revision))
        for raw in paths.split(b'\0'):
            path = raw.decode('utf-8', errors='surrogateescape')
            if raw and private_path(path):
                found.append((label, path))
    return found


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--base', help='Also inspect all committed trees in BASE..HEAD instead of the index')
    args = parser.parse_args(argv)
    try:
        found = violations(ROOT, args.base)
    except (OSError, subprocess.CalledProcessError):
        print('Public boundary check failed: Git source or base is unavailable.', file=sys.stderr)
        return 2
    if found:
        print('Publication refused: reserved private paths are tracked.', file=sys.stderr)
        for revision, path in found:
            print(f'{revision}: {ascii(path)}', file=sys.stderr)
        return 1
    print('Public path boundary passed; content and disclosure review are still required.')
    return 0


if __name__ == '__main__':
    sys.exit(main())
