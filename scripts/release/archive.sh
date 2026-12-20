#!/usr/bin/env bash
set -euo pipefail
# macOS bsdtar otherwise serializes xattrs as ._ files that older updaters reject.
COPYFILE_DISABLE=1 tar -czf "$1" -C "$2" ember README.md
# macOS tar -t can hide AppleDouble entries. Inspect the actual member list.
python3 - "$1" <<'PY'
import sys
import tarfile

with tarfile.open(sys.argv[1], 'r:gz') as archive:
    if archive.getnames() != ['ember', 'README.md'] or not all(m.isfile() for m in archive):
        sys.exit(f'Invalid release archive members: {archive.getnames()}')
PY
