"""Exercise the CI entry point against actual git snapshots."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile


checker = Path(__file__).with_name('decision_scope.py').resolve()


def git(*args):
    return subprocess.check_output(['git', *args], text=True).strip()


def commit(path, body):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(body, encoding='utf-8')
    git('add', '.')
    git('commit', '-qm', 'fixture')
    return git('rev-parse', 'HEAD')


def check(base, expected):
    result = subprocess.run([sys.executable, checker, base], capture_output=True, text=True)
    assert result.returncode == expected, (base, result)
    if expected:
        assert 'ADR not allowed' in result.stderr, result.stderr
    if os.getenv('REFERENCE_CHECKER'):
        ref = subprocess.run([sys.executable, os.environ['REFERENCE_CHECKER'], 'decisions',
                              '.', '--repo', 'daruma', '--changed-from', base], capture_output=True)
        assert ref.returncode == expected, ref


with tempfile.TemporaryDirectory() as tmp:
    os.chdir(tmp)
    git('init', '-q')
    git('config', 'user.name', 'Fixture')
    git('config', 'user.email', 'fixture@example.invalid')
    old = Path('docs/adr/old.md')
    base = commit(old, 'legacy')
    current = commit(Path('docs/README.md'), 'See the canonical ADR.')
    check(base, 0)
    changed = commit(old, 'revised')
    check(current, 1)
    old.unlink()
    clean = commit(Path('docs/README.md'), 'See the historical version.')
    check(changed, 0)
    marked = commit(Path('guide.mdx'), '---\ndoc_type: "adr"\n---\n')
    check(clean, 1)
    commit(Path('nested/adr/new.md'), 'no metadata')
    check(marked, 1)
    print('Decision scope: 5 snapshot checks passed')
