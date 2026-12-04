"""Costruzione riproducibile degli artefatti Linux di release.

Esegue `Dockerfile.release` (immagine fissata per digest, SOURCE_DATE_EPOCH,
rimappatura dei percorsi, strip) senza cache e porta gli artefatti in
`--uscita`: `dist/<wheel>`, `prove/<wheel delle prove>`, `cli/plenora-data`.
Con `--doppia` costruisce due volte in due cartelle e pretende gli stessi nomi
e gli stessi byte: la seconda costruzione e' la prova che la prima e'
riproducibile, e in `--uscita` finiscono i byte della prima.

    python scripts/costruzione_riproducibile.py --doppia --uscita target/costruito

SOURCE_DATE_EPOCH e' la data del commit corrente (`git log -1 --format=%ct`),
salvo `--epoch`. Stampa i digest SHA-256 degli artefatti.
"""
import argparse
import hashlib
import pathlib
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]


def epoch_del_commit() -> str:
    return subprocess.check_output(['git', 'log', '-1', '--format=%ct'], cwd=ROOT, text=True).strip()


def costruisci(destinazione: pathlib.Path, epoch: str) -> None:
    destinazione.mkdir(parents=True, exist_ok=False)
    subprocess.check_call([
        'docker', 'build', '--no-cache', '--file', str(ROOT / 'Dockerfile.release'), '--target', 'artifacts',
        '--build-arg', f'SOURCE_DATE_EPOCH={epoch}', '--output', f'type=local,dest={destinazione}', str(ROOT),
    ])


def artefatti(cartella: pathlib.Path) -> dict[str, str]:
    """Percorso relativo -> SHA-256, con la forma attesa: una wheel, una wheel delle prove, la CLI."""
    file = sorted(p for p in cartella.rglob('*') if p.is_file())
    relativi = [p.relative_to(cartella).as_posix() for p in file]
    wheel = [r for r in relativi if r.startswith('dist/') and r.endswith('.whl') and 'manylinux_2_34_x86_64' in r]
    prove = [r for r in relativi if r.startswith('prove/') and r.endswith('.whl') and 'manylinux_2_34_x86_64' in r]
    if len(wheel) != 1 or len(prove) != 1 or sorted(relativi) != sorted([*wheel, *prove, 'cli/plenora-data']):
        raise SystemExit(f'artefatti inattesi in {cartella}: {relativi}')
    return {p.relative_to(cartella).as_posix(): hashlib.sha256(p.read_bytes()).hexdigest() for p in file}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--uscita', type=pathlib.Path, required=True)
    parser.add_argument('--doppia', action='store_true', help='costruisce due volte e confronta i byte')
    parser.add_argument('--epoch', help='SOURCE_DATE_EPOCH (default: data del commit corrente)')
    args = parser.parse_args()
    epoch = args.epoch or epoch_del_commit()
    lavoro = ROOT / 'target' / 'riproducibile'
    if lavoro.exists():
        shutil.rmtree(lavoro)
    prima = lavoro / 'a'
    costruisci(prima, epoch)
    digest = artefatti(prima)
    if args.doppia:
        seconda = lavoro / 'b'
        costruisci(seconda, epoch)
        altri = artefatti(seconda)
        diversi = sorted(set(digest) ^ set(altri)) + sorted(n for n in digest if n in altri and digest[n] != altri[n])
        if diversi:
            raise SystemExit('costruzione NON riproducibile, artefatti diversi: ' + ', '.join(diversi))
    for relativo in digest:
        destinazione = args.uscita / relativo
        destinazione.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(prima / relativo, destinazione)
    for relativo, sha in sorted(digest.items()):
        print(f'{sha}  {relativo}')
    print('PASS costruzione' + (' riproducibile (due costruzioni, stessi byte)' if args.doppia else '') + f' epoch={epoch}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
