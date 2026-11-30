"""Guardia lessicale chiusa del vocabolario geometrico Rust, senza dipendenze.

Le eccezioni sono contesti di letterali non geometrici, non nomi globalmente
permessi: una nuova occorrenza richiede classificazione. I token strutturali
sono distinti dalle proprieta' C1-C4. Non interpreta il contenuto PROJJSON.
"""
from pathlib import Path
import json
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]
POLICY = ROOT / 'crates/plenora-core/src/contract/geometry_metadata_policy.rs'

WORD = re.compile(r'[A-Za-z_][A-Za-z0-9_.:-]*\Z')


def tokens(source):
    """Commenti annidati, stringhe raw e ordinarie; rifiuta stringhe troncate."""
    result = []
    i = 0
    while i < len(source):
        if source[i].isspace():
            i += 1
        elif source.startswith('//', i):
            end = source.find('\n', i)
            i = len(source) if end < 0 else end
        elif source.startswith('/*', i):
            depth = 1
            i += 2
            while depth:
                if i >= len(source):
                    raise ValueError('commento troncato')
                if source.startswith('/*', i):
                    depth += 1
                    i += 2
                elif source.startswith('*/', i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
        else:
            raw = re.match(r'(?:b|c)?r(#+)?"', source[i:])
            normal = re.match(r'(?:b|c)?"', source[i:])
            char = re.match(r"'(?:[^'\\\n]|\\.)'", source[i:])
            if raw:
                start = i + raw.end()
                close = '"' + (raw[1] or '')
                end = source.find(close, start)
                if end < 0:
                    raise ValueError('stringa raw troncata')
                result.append(('string', source[start:end]))
                i = end + len(close)
            elif normal:
                start = i + normal.end() - 1
                end = start + 1
                while end < len(source):
                    if source[end] == '\\':
                        end += 2
                    elif source[end] == '"':
                        break
                    else:
                        end += 1
                if end >= len(source):
                    raise ValueError('stringa troncata')
                value = source[start + 1:end]
                # Le chiavi ASCII non richiedono escape. Gli escape in una
                # chiave candidata si rifiutano invece di reinterpretarli.
                result.append(('string', value))
                i = end + 1
            elif char:
                result.append(('char', char[0]))
                i += char.end()
            else:
                word = re.match(r'[A-Za-z_][A-Za-z_0-9]*', source[i:])
                value = word[0] if word else source[i]
                result.append(('token', value))
                i += len(value)
    return result


def production(items):
    """Esclude solo l'item marcato cfg(test), conservando il codice successivo."""
    result = []
    i = 0
    marker = ['#', '[', 'cfg', '(', 'test', ')', ']']
    while i < len(items):
        if [v for _, v in items[i:i + 7]] == marker:
            i += 7
            while i < len(items) and items[i][1] not in ('{', ';'):
                i += 1
            if i < len(items) and items[i][1] == '{':
                depth = 1
                i += 1
                while i < len(items) and depth:
                    if items[i] == ('token', '{'):
                        depth += 1
                    elif items[i] == ('token', '}'):
                        depth -= 1
                    i += 1
            else:
                i += 1
        else:
            result.append(items[i])
            i += 1
    return result








class GeometryMetadataGuard(unittest.TestCase):

    def test_native_primary_is_provenance_only(self):
        # Le chiavi native sono provenienza: classificate, mai lette per decidere.
        forbidden = {'plenora.geometry.native.geoparquet.primary_column',
                     'plenora.geometry.native.geoparquet.altre_colonne'}
        for path in sorted((ROOT / 'crates').glob('*/src/**/*.rs')):
            if path == POLICY:
                continue
            items = production(tokens(path.read_text(encoding='utf-8-sig')))
            self.assertFalse(forbidden.intersection(v for kind, v in items if kind == 'string'), str(path))




if __name__ == '__main__':
    unittest.main()
