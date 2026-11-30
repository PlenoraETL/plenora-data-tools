"""Avvisi crate per crate, offline, per i quattro grafi del rilascio.

Il grafo e i testi si raccolgono dalla cache Cargo in target.
Solo i supplementi con provenienza indipendente sono versionati.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

try:
    from . import strict_json
except ImportError:
    import strict_json

ROOT = Path(__file__).resolve().parents[1]
SUPPLEMENTI = ROOT / 'assurance/licenze-supplementari'
TESTI = ROOT / 'target/avvisi-crate/licenze'
TARGETS = ('x86_64-unknown-linux-gnu', 'x86_64-pc-windows-msvc')
PRODOTTI = ('cli', 'wheel')
NOMI = re.compile(r'^(LICEN[CS]E|COPYING|NOTICE|COPYRIGHT|UNLICENSE)', re.I)
# Un COPYING o un NOTICE possono essere soli rinvii (copyright e link alle
# condizioni): l'avviso completo pretende almeno un testo con nome LICENSE.
CONDIZIONI = re.compile(r'^(LICEN[CS]E|UNLICENSE)', re.I)
# Le eccezioni dichiarate alla regola dei nomi: un COPYING che **e'** il testo
# pieno delle condizioni. L'impronta ancora l'eccezione a quei byte: se il
# testo cambia, l'eccezione muore e la regola torna a valere.
COPYING_COMPLETO = {
    # BSD-3-Clause intero (redistribution and use... provided that the
    # following conditions are met), non un rinvio.
    ('snap-1.1.2', '7ca1297d23644e30bd489193a82a33f324e5fe33f25df4195649b91b883df967'),
}
BLOB = re.compile(r'[0-9a-f]{40}')


def impronta(data: bytes) -> str:
    """Normalizza solo i fine riga, anche nei checkout Windows."""
    return hashlib.sha256(data.replace(b'\r\n', b'\n')).hexdigest()


def impronte_blob(data: bytes) -> tuple[str, str]:
    """Le impronte git possibili del testo conservato.

    L'impronta del blob e' sui byte esatti dell'upstream, ma il checkout
    locale puo' normalizzare i fine riga: si ricostruiscono le due forme
    pure, LF e CRLF, e il blob dichiarato deve essere una delle due.
    """
    lf = data.replace(b'\r\n', b'\n')
    crlf = lf.replace(b'\n', b'\r\n')
    return tuple(hashlib.sha1(b'blob %d\x00' % len(v) + v).hexdigest() for v in (lf, crlf))


def errori_provenienza(key: str, item: dict, data: bytes) -> None:
    """Un testo supplementare entra solo con provenienza provata dai byte.

    `origine` deve nominare l'URL https del testo e `git_blob` l'impronta che
    Git da' a quel blob: il gate la ricalcola offline dai byte conservati.
    """
    origine = str(item.get('origine', ''))
    blob = str(item.get('git_blob', ''))
    if not origine.startswith('https://') or not BLOB.fullmatch(blob):
        raise ValueError(f'{key}: testo supplementare senza provenienza (origine https e git_blob)')
    if blob not in impronte_blob(data):
        raise ValueError(f'{key}: il testo non e il blob git dichiarato dalla origine')


def json_bytes(value: object) -> bytes:
    return (json.dumps(value, ensure_ascii=False, indent=2) + '\n').encode('utf-8')


def cargo(*args: str) -> str:
    # Il colore si spegne per questa invocazione: la CI imposta
    # CARGO_TERM_COLOR=always e le sequenze ANSI romperebbero il parser.
    ambiente = {**os.environ, 'CARGO_TERM_COLOR': 'never'}
    return subprocess.check_output(
        ['cargo', *args, '--offline', '--locked'],
        cwd=ROOT, text=True, encoding='utf-8', env=ambiente,
    )


def grafo() -> tuple[dict, dict]:
    """Cargo sceglie cfg e feature; normal esclude dev/build e proc-macro.

    cargo tree non ha --release: i profili non cambiano la risoluzione.
    Le feature sono quelle di cargo build --release e di maturin release.
    """
    metadata = json.loads(cargo('metadata', '--format-version', '1'))
    packages = {}
    for p in metadata['packages']:
        key = f"{p['name']}-{p['version']}"
        if key in packages:
            raise ValueError('identita Cargo ambigua')
        p['nostro'] = p['id'] in metadata['workspace_members']
        packages[key] = p
    graphs = {}
    for target in TARGETS:
        for prodotto in PRODOTTI:
            root = 'plenora-cli' if prodotto == 'cli' else 'plenora-data-py'
            args = ['tree', '-p', root, '--target', target, '-e', 'normal,no-proc-macro',
                    '--prefix', 'none', '--format', '{p}']
            if prodotto == 'wheel':
                args += ['--features', 'pyo3/extension-module']
            keys = set()
            lines = cargo(*args).splitlines()
            for line in lines:
                match = re.fullmatch(r'(\S+) v(\S+)(?: \([^\n]*\))?(?: \(\*\))?', line)
                if not match:
                    raise ValueError('formato cargo tree non riconosciuto')
                key = f'{match[1]}-{match[2]}'
                keys.add(key)
            if not keys:
                raise ValueError('grafo Cargo vuoto')
            if prodotto == 'wheel':
                # Anche i wheel delle prove vengono caricati dalla CI. Le sonde
                # devono mantenere lo stesso insieme di crate della release.
                probe_args = args.copy()
                probe_args[-1] += ',sonde-di-prova'
                if set(cargo(*probe_args).splitlines()) != set(lines):
                    raise ValueError('le sonde cambiano il grafo: registrare un profilo dedicato')
            graphs[f'{prodotto}/{target}'] = sorted(keys)
    return graphs, {k: packages[k] for k in sorted(set().union(*map(set, graphs.values())))}


def file_del_pacchetto(package: dict) -> dict[str, bytes]:
    """Include NOTICE e licenze native annidate, senza appiattire i nomi."""
    root = Path(package['manifest_path']).parent.resolve()
    paths = {p for p in root.rglob('*') if p.is_file() and NOMI.match(p.name)}
    if package.get('license_file'):
        path = (root / package['license_file']).resolve()
        if not path.is_relative_to(root) or not path.is_file():
            raise ValueError('license-file assente o esterno al pacchetto')
        paths.add(path)
    result = {}
    # Ordine per byte del percorso POSIX: il confronto fra Path su Windows
    # ignora le maiuscole, e produrrebbe un registro con un ordine che Linux
    # non riproduce (visto su aws-lc-sys in database-tools).
    for path in sorted(paths, key=Path.as_posix):
        if path.is_symlink() or not path.resolve().is_relative_to(root):
            raise ValueError('testo di licenza esterno al pacchetto')
        data = path.read_bytes().replace(b'\r\n', b'\n')
        if not data.strip():
            raise ValueError('testo di licenza vuoto')
        result[path.relative_to(root).as_posix()] = data
    if package.get('nostro') and (ROOT / 'LICENSE').is_file():
        result['LICENSE'] = (ROOT / 'LICENSE').read_bytes().replace(b'\r\n', b'\n')
    return result


def percorso(value: str) -> str:
    if (not isinstance(value, str) or not value or '\\' in value or ':' in value
            or any(p in ('', '.', '..') for p in value.split('/'))):
        raise ValueError('percorso di avviso non valido')
    return value


def registro() -> dict:
    """Raccoglie il grafo corrente in target; conserva solo fonti esterne al pin."""
    global TESTI
    parent = ROOT / 'target/avvisi-crate'
    parent.mkdir(parents=True, exist_ok=True)
    TESTI = Path(tempfile.mkdtemp(prefix='testi-', dir=parent))
    graphs, packages = grafo()
    supplements = strict_json.loads((SUPPLEMENTI / 'provenienza.json').read_text('utf-8'))
    entries = {}
    for key, package in packages.items():
        entry = {'nome': package['name'], 'versione': package['version'],
                 'licenza': package['license'], 'repository': package['repository'],
                 'autori': package['authors'], 'nostro': package['nostro'], 'avvisi': []}
        files = file_del_pacchetto(package)
        for name, data in files.items():
            destination = TESTI / key / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(data)
            entry['avvisi'].append({'file': name, 'sha256': impronta(data), 'origine': 'pacchetto'})
        for item in supplements.get(key, []):
            name = percorso(item['file'])
            data = (SUPPLEMENTI / key / name).read_bytes().replace(b'\r\n', b'\n')
            if impronta(data) != item['sha256']:
                raise ValueError('supplemento di licenza alterato')
            errori_provenienza(key, item, data)
            if name in files:
                if files[name] != data:
                    raise ValueError('supplemento in conflitto col pacchetto corrente')
                continue
            destination = TESTI / key / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(data)
            entry['avvisi'].append(item)
        if not entry['avvisi']:
            raise ValueError('testi di licenza assenti nel pacchetto e nei supplementi')
        entries[key] = entry
    return {'schema_version': 1, 'profilo': 'release', 'grafi': graphs, 'crate': entries}


def contenuti(dati: dict, *, incompleti: bool = False) -> dict[str, bytes]:
    """Valida gli avvisi raccolti prima di usarli: niente eccezioni implicite."""
    if dati['schema_version'] != 1:
        raise ValueError('schema avvisi sconosciuto')
    packages = dati['crate']
    required = set().union(*map(set, dati['grafi'].values()))
    if not required or required != set(packages):
        raise ValueError('registro e grafi discordanti')
    output = {}
    missing = []
    for key, entry in sorted(packages.items()):
        percorso(key)
        if not entry['avvisi']:
            if not entry.get('mancante'):
                raise ValueError('crate senza avviso ne ragione')
            missing.append(key)
        elif entry.get('mancante'):
            raise ValueError('ragione di assenza obsoleta')
        for item in entry['avvisi']:
            path = key + '/' + percorso(item['file'])
            if path in output:
                raise ValueError('avviso duplicato')
            data = (TESTI / path).read_bytes().replace(b'\r\n', b'\n')
            if not data.strip() or impronta(data) != item['sha256']:
                raise ValueError('testo di licenza alterato: ' + path)
            if item.get('origine') != 'pacchetto':
                errori_provenienza(key, item, data)
            output[path] = data
        if entry['avvisi'] and not any(
            CONDIZIONI.match(item['file'].split('/')[-1])
            or (key, item['sha256']) in COPYING_COMPLETO
            for item in entry['avvisi']
        ):
            raise ValueError(f'{key}: soli rinvii (COPYING/NOTICE), manca il testo delle condizioni')
    actual = {p.relative_to(TESTI).as_posix() for p in TESTI.rglob('*') if p.is_file()}
    if actual != set(output):
        raise ValueError('testi non registrati o mancanti')
    if missing and not incompleti:
        raise ValueError('testi assenti nel checkout/cache, rilascio bloccato: ' + ', '.join(missing))
    return output





def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args()
    try:
        data = registro()
        contenuti(data)
        print(f"Avvisi verificati: {len(data['crate'])} crate, quattro grafi release")
        return 0
    except (ValueError, OSError, KeyError, subprocess.CalledProcessError) as error:
        print(f'Avvisi crate: {error}')
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
