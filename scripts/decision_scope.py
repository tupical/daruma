"""Daruma is an implementation repo: link to decisions, never host new ADRs.

No decision status or metadata makes a changed ADR valid here. Check the
committed blobs, not working-tree paths (including symlink destinations).
"""
import os
from pathlib import PurePosixPath
import subprocess
import sys


def declares_adr(text):
    lines = iter(text.splitlines())
    if next(lines, '').strip() != '---':
        return False
    for line in lines:
        if line.strip() == '---':
            break
        key, _, value = line.partition(':')
        if key.strip() == 'doc_type' and value.strip().strip('"\'').strip() == 'adr':
            return True
    return False


def main(base):
    if not base or not base.strip('0'):
        base = 'HEAD^'  # manual dispatch; never silently compare HEAD with itself
    diff = subprocess.check_output(['git', 'diff', '--name-only', '--no-renames',
                                    '--diff-filter=ACMT', '-z', base, 'HEAD', '--'])
    rejected = False
    for name in diff.split(b'\0'):
        if not name.endswith((b'.md', b'.mdx')):
            continue
        path = PurePosixPath(os.fsdecode(name))
        blob = subprocess.check_output(['git', 'cat-file', 'blob', f'HEAD:{path}'])
        if 'adr' in path.parts or declares_adr(blob.decode('utf-8-sig')):
            print(f'ADR not allowed in Daruma: {str(path)!r}; link to the owner instead.',
                  file=sys.stderr)
            rejected = True
    return int(rejected)


if __name__ == '__main__':
    sys.exit(main(sys.argv[1]))
