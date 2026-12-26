"""Exercise accidental forced tracking and private material left in commit history."""
import pathlib
import subprocess
import tempfile
import unittest

from check_public_boundary import private_path, violations


class PublicBoundaryTests(unittest.TestCase):
    def test_reserved_paths_are_case_insensitive_and_nested(self):
        for path in ('private/idea.md', 'docs/Proprietary/design.rs', '.private/x',
                     'aether-private/x', 'customer-data/x', 'inventions/x',
                     'confidential/x', '.env', 'config/.env.local', r'docs\PRIVATE\x'):
            with self.subTest(path=path):
                self.assertTrue(private_path(path))

    def test_public_names_are_not_substring_matches(self):
        for path in ('docs/PRIVATE_WORK.md', 'scripts/test_public_boundary.py',
                     'core/src/private_api.rs', 'docs/environment.md', 'docs/ip.md'):
            self.assertFalse(private_path(path))

    def test_guard_does_not_claim_to_classify_arbitrary_inventions(self):
        self.assertFalse(private_path('core/src/new_algorithm.rs'))

    def test_forced_ignored_file_is_rejected_from_index(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = pathlib.Path(directory)
            self.git(repo, 'init', '-q')
            (repo / '.gitignore').write_text('private/\n')
            (repo / 'private').mkdir()
            (repo / 'private/notes.md').write_text('fixture only')
            self.git(repo, 'add', '-f', 'private/notes.md')
            self.assertEqual(violations(repo), [('index', 'private/notes.md')])

    def test_removed_private_file_still_blocks_outgoing_history(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = pathlib.Path(directory)
            self.git(repo, 'init', '-q')
            self.git(repo, 'config', 'user.name', 'Boundary test')
            self.git(repo, 'config', 'user.email', 'boundary@example.invalid')
            (repo / 'README.md').write_text('public fixture')
            self.git(repo, 'add', 'README.md')
            self.git(repo, 'commit', '-qm', 'base')
            base = self.git(repo, 'rev-parse', 'HEAD').decode().strip()
            (repo / '.env').write_text('fixture only')
            self.git(repo, 'add', '.env')
            self.git(repo, 'commit', '-qm', 'accident')
            self.git(repo, 'rm', '-q', '.env')
            self.git(repo, 'commit', '-qm', 'remove')
            self.assertEqual(violations(repo), [])
            found = violations(repo, base)
            self.assertEqual([path for _, path in found], ['.env'])

    def test_invalid_base_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = pathlib.Path(directory)
            self.git(repo, 'init', '-q')
            with self.assertRaises(subprocess.CalledProcessError):
                violations(repo, 'nonexistent-base')

    @staticmethod
    def git(repo, *args):
        return subprocess.check_output(['git', *args], cwd=repo, stderr=subprocess.PIPE)


if __name__ == '__main__':
    unittest.main()
