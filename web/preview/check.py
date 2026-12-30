"""Exercise an instrumented temporary copy of the offline preview in Chromium."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent


def main():
    source = HERE / 'index.html'
    if not source.is_file():
        raise SystemExit('Missing web/preview/index.html')
    page = source.read_text(encoding='utf-8')
    for directive in ("default-src 'none'", "connect-src 'none'", "form-action 'none'"):
        if directive not in page:
            raise SystemExit(f'Missing CSP directive: {directive}')
    chrome = (os.environ.get('CHROME') or shutil.which('chromium')
              or shutil.which('google-chrome')
              or '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome')
    with tempfile.TemporaryDirectory(prefix='ember-preview-') as directory:
        root = Path(directory)
        tests = (HERE / 'check.js').read_text(encoding='utf-8')
        target = root / 'check.html'
        target.write_text(page.replace('</html>', f'<script>{tests}</script></html>'),
                          encoding='utf-8')
        result = subprocess.run([
            chrome, '--headless', '--disable-background-networking', '--no-first-run',
            '--disable-sync', f'--user-data-dir={root / "profile"}', '--dump-dom',
            target.as_uri(),
        ], timeout=60, capture_output=True, text=True)
        if result.returncode or '<body data-result="passed">' not in result.stdout:
            raise SystemExit(result.stderr[-1200:] + '\n' + result.stdout[-600:])
    print('PASS: offline web preview · profiles, settings, editor and simulations')


if __name__ == '__main__':
    main()
