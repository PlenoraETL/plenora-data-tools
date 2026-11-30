"""Compare CLI/Rust with the installed Python SDK and export canonical Arrow data."""
import hashlib
import json
import os
from pathlib import Path
import struct
import sys

import plenora_data as pd
import pyarrow as pa


def encode(value):
    if isinstance(value, float):
        return {'float64': struct.pack('>d', value).hex()}
    if isinstance(value, bytes):
        return {'bytes': value.hex()}
    if isinstance(value, dict):
        return {key: encode(item) for key, item in sorted(value.items())}
    if isinstance(value, (list, tuple)):
        return [encode(item) for item in value]
    if value is None or isinstance(value, (str, int, bool)):
        return value
    raise TypeError('tipo Arrow non previsto dalla matrice fissa')


def canonical(table):
    def metadata(values):
        return sorted((k.hex(), v.hex()) for k, v in (values or {}).items())
    schema = {'metadata': metadata(table.schema.metadata), 'fields': [
        {'name': f.name, 'type': str(f.type), 'nullable': f.nullable, 'metadata': metadata(f.metadata)}
        for f in table.schema]}
    data = encode(table.to_pylist())
    fingerprint = hashlib.sha256(json.dumps(data, sort_keys=True, separators=(',', ':'), ensure_ascii=True).encode()).hexdigest()
    return {'schema': schema, 'rows': table.num_rows, 'data_sha256': fingerprint}


def read(path):
    with pa.memory_map(str(path), 'r') as source:
        return pa.ipc.open_file(source).read_all()


def main(root, output):
    names = json.loads((root / 'cases.json').read_text('utf-8'))
    if set(names) != {'tabellare', 'binaria', 'collettiva', 'dissolve', 'sjoin', 'make_valid',
                      'manifesto_non_valido', 'crs_mancante', 'limite_superato'} or len(names) != 9:
        raise ValueError('matrice incompleta o duplicata')
    evidence = []
    for name in names:
        directory = root / name
        expected = json.loads((directory / 'rust-cli.json').read_text('utf-8'))
        plan = json.loads((directory / 'plan.json').read_text('utf-8'))
        actual = {}
        for mode in ('validate', 'run'):
            try:
                inputs = {'t': directory / 'input.arrow'}
                if mode == 'validate':
                    report = pd.validate(plan, inputs)
                else:
                    report = pd.run(plan, inputs, outputs={'o': directory / 'sdk.arrow'}, overwrite=True).result
                result = {'status': 'ok', 'result': report}
            except pd.PlenoraError as error:
                result = {'status': 'error', 'error': {key: getattr(error, key) for key in
                          ('code', 'category', 'phase', 'remote_effect', 'retry')}}
            if result != expected[mode]:
                raise AssertionError(f'{name}/{mode}: SDK diverso da CLI/Rust: {result!r} != {expected[mode]!r}')
            actual[mode] = result
        if actual['run']['status'] == 'ok':
            tables = [read(directory / f'{surface}.arrow') for surface in ('rust', 'cli', 'sdk')]
            for table in tables[1:]:
                if not tables[0].equals(table, check_metadata=True):
                    raise AssertionError(f'{name}: dati Arrow diversi')
            actual['arrow'] = canonical(tables[0])
        evidence.append({'case': name, **actual})
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(evidence, sort_keys=True, indent=2) + '\n', encoding='utf-8')
    print(f'{len(evidence)} manifesti, run e validate equivalenti su CLI/SDK/Rust')


if __name__ == '__main__':
    main(Path(sys.argv[1]), Path(os.environ.get('PLENORA_EQUIVALENZA_OUT', 'target/equivalenza/locale.json')))
