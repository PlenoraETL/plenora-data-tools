"""Identita del tag e note di rilascio, senza pubblicare."""
from datetime import date
from pathlib import Path
import os
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def note(tag, version, changelog):
    if tag != 'v' + version:
        raise ValueError('tag diverso dalla versione del workspace')
    pattern = r'^## \[' + re.escape(version) + r'\] - (\d{4}-\d{2}-\d{2})\n(.*?)(?=^## |\Z)'
    match = re.search(pattern, changelog, re.M | re.S)
    if match is None:
        raise ValueError('voce del changelog assente o non datata')
    date.fromisoformat(match[1])
    return match[2].strip() + '\n'


def main():
    version = tomllib.loads((ROOT / 'Cargo.toml').read_text('utf-8'))['workspace']['package']['version']
    # Prova a secco (workflow_dispatch): il tag e' v<versione> per costruzione
    # e non c'e' un riferimento da confrontare; il resto e' identico.
    prova = os.environ.get('PROVA_A_SECCO') == 'true'
    tag = 'v' + version if prova else os.environ.get('RELEASE_TAG', '')
    notes = note(tag, version, (ROOT / 'CHANGELOG.md').read_text('utf-8'))
    if os.environ.get('PLENORA_TAG_SOLO_NOTE') != '1':
        def git(*args):
            return subprocess.check_output(['git', *args], cwd=ROOT, text=True).strip()
        revision = git('rev-parse', 'HEAD')
        if not prova and git('rev-parse', 'refs/tags/' + tag + '^{commit}') != revision:
            raise ValueError('checkout diverso dal commit del tag')
        if git('status', '--porcelain'):
            raise ValueError('checkout non pulito')
        with open(os.environ['GITHUB_OUTPUT'], 'a', encoding='utf-8') as output:
            output.write('versione=' + version + '\nrevisione=' + revision + '\n')
    destination = ROOT / 'target/release-notes.md'
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(notes, encoding='utf-8')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
