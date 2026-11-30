"""Costruisce e prova wheel native isolate, con e senza sonde."""
from pathlib import Path
import os
import subprocess
import sys
import tempfile
import venv

ROOT = Path(__file__).resolve().parents[1]


def main():
    # Le dipendenze della suite sono installate nell'interprete chiamante dalla CI.
    # Un percorso esplicito permette di riusare una raccolta locale gia installata.
    dependencies = os.environ.get('PLENORA_QUALIFICA_DIPENDENZE')
    with tempfile.TemporaryDirectory(prefix='plenora-qualifica-sdk-') as temporary:
        directory = Path(temporary)
        venv.EnvBuilder(system_site_packages=True, with_pip=True).create(directory / 'venv')
        python = directory / 'venv' / ('Scripts/python.exe' if os.name == 'nt' else 'bin/python')
        if dependencies:
            source = Path(dependencies).resolve(strict=True)
            site = subprocess.check_output([str(python), '-c', 'import sysconfig; print(sysconfig.get_path("purelib"))'], text=True).strip()
            (Path(site) / 'qualifica-dipendenze.pth').write_text(str(source) + '\n', encoding='utf-8')
        environment = {**os.environ, 'PYO3_PYTHON': str(python), 'CARGO_INCREMENTAL': '0'}
        environment.pop('PYTHONPATH', None)

        def run(command):
            print(' '.join(map(str, command)), flush=True)
            subprocess.run(list(map(str, command)), cwd=ROOT, env=environment, check=True)

        # Rifiuta una raccolta locale con versioni diverse dai pin della suite.
        run([python, '-c',
             'import importlib.metadata as m; from packaging.requirements import Requirement; '
             'from pathlib import Path; '
             'req=[Requirement(s) for s in Path("requirements-sdk-tests.txt").read_text().splitlines() '
             'if s.strip() and not s.lstrip().startswith("#")]; '
             'bad=[r.name for r in req if (r.marker is None or r.marker.evaluate()) '
             'and not r.specifier.contains(m.version(r.name))]; '
             'raise SystemExit("dipendenze SDK diverse dai pin" if bad else 0)'])
        for kind, features in [('prove', ['--features', 'sonde-di-prova']), ('rilascio', [])]:
            wheels = directory / kind
            run(['maturin', 'build', '--locked', '--interpreter', python,
                 '--manifest-path', 'crates/plenora-data-py/Cargo.toml', '--out', wheels, *features])
            files = list(wheels.glob('*.whl'))
            if len(files) != 1:
                raise ValueError('costruzione SDK senza un solo wheel')
            run([python, 'scripts/licenze_artefatto.py', '--tipo', 'wheel',
                 '--input', files[0], '--output', files[0]])
            run([python, 'scripts/check-licenze-artefatto.py', '--tipo', 'wheel', '--input', files[0]])
            run([python, '-m', 'pip', 'install', '--no-deps', '--force-reinstall', files[0]])
            run([python, 'scripts/verifica_sdk_python.py', '--wheel', files[0],
                 *(['--rilascio'] if kind == 'rilascio' else [])])
            if kind == 'rilascio':
                run(['cargo', 'test', '-p', 'plenora-cli', '--test', 'equivalenza_superfici', '--locked'])
                run([python, 'scripts/equivalenza_superfici.py', 'target/equivalenza/casi'])
            if kind == 'prove':
                run(['cargo', 'run', '--locked', '-p', 'plenora-io', '--example', 'esporta_parita',
                     '--', directory / 'parita'])
                run(['cargo', 'build', '--locked', '-p', 'plenora-cli', '--bin', 'plenora-data',
                     '--example', 'parita_superfici'])
                suffix = '.exe' if os.name == 'nt' else ''
                run([ROOT / ('target/debug/examples/parita_superfici' + suffix), directory / 'parita',
                     ROOT / ('target/debug/plenora-data' + suffix)])
                run([python, 'scripts/verifica_parita_superfici.py', directory / 'parita'])
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
