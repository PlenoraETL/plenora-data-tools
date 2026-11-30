"""Confronta gli esiti canonici prodotti realmente dai due runner CI."""
import json
from pathlib import Path
import sys


def compare(left, right):
    """Nessuna normalizzazione aggiuntiva al confine fra piattaforme."""
    if not left or not right:
        raise ValueError('artefatto vuoto')
    def index(rows):
        result = {row['case']: row for row in rows}
        if len(result) != len(rows):
            raise ValueError('casi duplicati')
        return result
    first, second = index(left), index(right)
    return [case for case in sorted(first.keys() | second.keys())
            if first.get(case) != second.get(case)]


if __name__ == '__main__':
    left, right = (json.loads(Path(path).read_text('utf-8')) for path in sys.argv[1:])
    differences = compare(left, right)
    if differences:
        raise SystemExit('Esiti diversi Linux/Windows: ' + ', '.join(differences))
    print(f'{len(left)} casi equivalenti Linux/Windows')
