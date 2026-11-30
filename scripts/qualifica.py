"""Qualifica locale e CI: esiti completi, log e verbale, senza pubblicazione."""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
os.environ.setdefault("PYTHONDONTWRITEBYTECODE", "1")  # il checkout del pin deve restare identico: niente __pycache__
from pathlib import Path
import re
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]


def impronta():
    names = subprocess.check_output(
        ['git', 'ls-files', '--cached', '--others', '--exclude-standard', '-z'], cwd=ROOT)
    digest = hashlib.sha256()
    for name in sorted(set(names.split(b'\0')) - {b''}):
        path = ROOT / os.fsdecode(name)
        digest.update(name + b'\0')
        digest.update(path.read_bytes() if path.is_file() else b'<assente>')
        digest.update(b'\0')
    return digest.hexdigest()


def piano(rigenera=False):
    from esegui_guardie import comandi
    gates = []

    def add(name, command, env=None, reason=None):
        gates.append(dict(gate=name, comando=command, ambiente=env or {}, motivo=reason))

    add("contratti/checkout", [sys.executable, "scripts/contracts_checkout.py"])
    for index, command in enumerate(comandi()):
        add('guardie/' + str(index), [sys.executable, *command])
    for script, args in [('avvisi_crate.py', [])]:
        add(script, [sys.executable, 'scripts/' + script, *args])
    add('pin-dipendenze', [sys.executable, 'scripts/verifica_policy.py'])
    add('dipendenze', [sys.executable, '.ci/plenora-dependencies/controlla_dipendenze.py',
                       '--repo', '.', '--nome', 'plenora-data-tools2'])
    add('fmt', ['cargo', 'fmt', '--check'])
    add('fuzz/fmt', ['cargo', 'fmt', '--manifest-path', 'fuzz/Cargo.toml', '--check'])
    anti = ['-D', 'unsafe-code']
    for lint in ('unwrap_used', 'expect_used', 'panic', 'unreachable', 'todo', 'unimplemented'):
        anti.extend(['-D', 'clippy::' + lint])
    for features in ([], ['--all-features']):
        suffix = '/sonde' if features else ''
        add('clippy' + suffix, ['cargo', 'clippy', '--workspace', '--all-targets', '--locked',
                               *features, '--', '-D', 'warnings'])
        add('anti-panic' + suffix, ['cargo', 'clippy', '--workspace', '--lib', '--locked',
                                   *features, '--', *anti])
    add('clippy/prova', [sys.executable, '-m', 'unittest', 'discover', '-s', 'scripts',
                         '-p', 'test_clippy_esito.py'], {'PLENORA_PROVA_CLIPPY': '1'})
    add('fuzz/check', ['cargo', 'check', '--manifest-path', 'fuzz/Cargo.toml', '--all-targets', '--locked'])
    add('rust/suite', ['cargo', 'test', '--workspace', '--locked', '--no-fail-fast'])
    add('rust/sonde', ['cargo', 'test', '-p', 'plenora-io', '--features', 'sonde-di-prova',
                      '--test', 'sonda_dei_controlli', '--locked'])
    add('shellcheck', ['shellcheck', '--version'])
    add('actionlint', ['actionlint'])
    add('sdk/wheel-native', [sys.executable, 'scripts/qualifica_sdk.py'])
    add('sdk/tipi', [sys.executable, '-m', 'mypy', '--config-file',
                     'crates/plenora-data-py/typing/mypy.ini', '--cache-dir', 'target/qualifica-mypy',
                     'crates/plenora-data-py/typing/sdk_contract.py',
                     'crates/plenora-data-py/python/plenora_data'],
        {'MYPYPATH': str(ROOT / 'crates/plenora-data-py/python')})
    # I workflow conservano i comandi dei gate ambientali, senza una copia congelata.
    import yaml
    for filename in ('notturno.yml', 'interop.yml', 'release.yml'):
        path = ROOT / '.github/workflows' / filename
        workflow = yaml.safe_load(path.read_text('utf-8'))
        for job_name, job in workflow['jobs'].items():
            for index, step in enumerate(job.get('steps', [])):
                if 'run' not in step and 'PyO3/maturin-action@' not in step.get('uses', ''):
                    continue
                command = step.get('run') or ('maturin ' + step['with']['command'] + ' ' + step['with']['args'])
                gates.append(dict(gate=f'{filename}/{job_name}/{index}', comando=command,
                                  ambiente={**workflow.get('env', {}), **job.get('env', {}), **step.get('env', {})},
                                  motivo='workflow con provisioning, matrice o artefatti: eseguire in CI/VM',
                                  matrice=job.get('strategy', {}).get('matrix', {})))
    add('contratti/cli', ['cargo', 'build', '--locked', '-p', 'plenora-cli'])
    for script in ('verifica_adozione.py', 'verifica_cli_contratti.py'):
        args = ['--contratti', 'target/contratti']
        if script == 'verifica_adozione.py':
            args += ['--senza-prove-esterne']
        if script == 'verifica_cli_contratti.py':
            args += ['--binario', 'target/debug/plenora-data' + ('.exe' if os.name == 'nt' else '')]
        add('contratti/' + script, [sys.executable, 'scripts/' + script, *args])
    return gates


def esegui(command, log, env, timeout):
    with log.open('w', encoding='utf-8') as output:
        try:
            return subprocess.run(command, cwd=ROOT, env=env, stdout=output,
                                  stderr=subprocess.STDOUT, timeout=timeout, check=False).returncode
        except (OSError, subprocess.TimeoutExpired) as error:
            output.write(str(error))
            return 125


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--solo-verifica', action='store_true')
    mode.add_argument('--rigenera', action='store_true')
    parser.add_argument('--timeout', type=int, default=7200)
    args = parser.parse_args(argv)
    if args.timeout <= 0:
        parser.error('--timeout deve essere positivo')
    directory = ROOT / 'target/qualifica' / datetime.now(timezone.utc).strftime('%Y%m%dT%H%M%S%fZ')
    directory.mkdir(parents=True)
    report = dict(modalita='rigenera' if args.rigenera else 'solo-verifica',
                  impronta_iniziale=impronta(), python=sys.version, piattaforma=sys.platform,
                  esito='in_corso', gate=[])
    path = directory / 'verbale.json'

    def save():
        path.write_text(json.dumps(report, ensure_ascii=False, indent=2) + '\n', encoding='utf-8')

    save()
    environment = {**os.environ, 'CARGO_INCREMENTAL': '0', 'CARGO_BUILD_JOBS': '4', 'PYTHONUTF8': '1'}
    environment.setdefault('PYO3_PYTHON', sys.executable)
    try:
        gates = piano(args.rigenera)
    except (ImportError, OSError, ValueError, KeyError) as error:
        report.update(esito='rosso', errore_piano=type(error).__name__)
        save()
        print('Piano non costruibile; verbale: ' + str(path), file=sys.stderr)
        return 1
    for index, gate in enumerate(gates):
        record = dict(gate, esito='da CI/VM' if gate['motivo'] else 'in_corso', durata=0)
        report['gate'].append(record)
        save()
        if not gate['motivo']:
            print('Eseguo ' + gate['gate'], flush=True)
            start = time.monotonic()
            log = directory / f'{index:03d}.log'
            code = esegui(gate['comando'], log, {**environment, **gate['ambiente']}, args.timeout)
            if gate['comando'][1:3] == ['-m', 'unittest']:
                counts = re.findall(r'^Ran (\d+) tests? in ', log.read_text('utf-8', errors='replace'), re.M)
                record['test_raccolti'] = int(counts[-1]) if counts else 0
                if not record['test_raccolti']:
                    code = 126
            record.update(esito='verde' if code == 0 else 'rosso', exit_code=code,
                          durata=round(time.monotonic() - start, 3), log=str(log.relative_to(ROOT)))
        save()
        print(f"{record['gate']} | {record['esito']} | {record['durata']}s", flush=True)
    report['impronta_finale'] = impronta()
    if args.solo_verifica and report['impronta_iniziale'] != report['impronta_finale']:
        report['gate'].append(dict(gate='albero-invariato', esito='rosso', durata=0,
                                   motivo='File versionati o non ignorati modificati durante la verifica'))
    failed = any(g['esito'] == 'rosso' for g in report['gate'])
    report['esito'] = ('rosso' if failed else 'locale_verde_con_rinvii'
                       if any(g['esito'] == 'da CI/VM' for g in report['gate']) else 'verde')
    save()
    print('\nGATE | ESITO | DURATA')
    for gate in report['gate']:
        print(f"{gate['gate']} | {gate['esito']} | {gate['durata']}s")
        if gate['esito'] == 'da CI/VM':
            print('  ' + str(gate['comando']))
    print('Verbale: ' + str(path))
    return int(failed)


if __name__ == '__main__':
    raise SystemExit(main())
