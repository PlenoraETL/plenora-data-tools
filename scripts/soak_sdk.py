"""Ripete cicli completi SDK, raccogliendo ogni esito in un verbale."""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--ripetizioni', type=int, default=10)
    args = parser.parse_args()
    if args.ripetizioni <= 0:
        parser.error('numero di ripetizioni non positivo')
    root = Path(__file__).resolve().parents[1]
    folder = root / 'target/soak' / datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%S%fZ')
    folder.mkdir(parents=True)
    results = []
    for index in range(args.ripetizioni):
        with (folder / f'{index:03d}.log').open('w', encoding='utf-8') as output:
            code = subprocess.run([sys.executable, 'scripts/qualifica_sdk.py'], cwd=root,
                                  stdout=output, stderr=subprocess.STDOUT, check=False).returncode
        results.append({'ciclo': index + 1, 'exit_code': code})
        (folder / 'verbale.json').write_text(json.dumps(results, indent=2) + '\n', encoding='utf-8')
        print('ciclo', index + 1, 'exit', code, flush=True)
    return int(any(result['exit_code'] for result in results))


if __name__ == '__main__':
    raise SystemExit(main())
