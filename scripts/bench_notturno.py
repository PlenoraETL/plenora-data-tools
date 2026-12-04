"""Fixture fisse, release, mediana di sette campioni; regressione oltre +15% e +1 ms."""
import argparse
from decimal import Decimal
import json
import math
import os
from pathlib import Path
import platform
import subprocess
import statistics

SUITE = 'data-tools-fixed-v1'
CASES = (
    ('plenora-kernels-table', 'bench_filter_sort', ['10000', '7'],
     ['filter_num_eq', 'filter_utf8_eq', 'sort_num', 'sort_group_num']),
    ('plenora-kernels-table', 'bench_aggregate', ['10000', '7'],
     ['aggregate_small_groups_mixed', 'aggregate_large_groups_sum', 'aggregate_large_groups_multi']),
    ('plenora-kernels-table', 'bench_joins', ['10000', '1000', '7'],
     ['join_inner_int64', 'join_left_int64', 'semi_join_int64', 'anti_join_int64',
      'join_inner_int64_highdup', 'join_inner_utf8', 'join_inner_float64']),
    ('plenora-kernels-geo', 'bench_notturno', [],
     ['geo_unario', 'geo_binario', 'geo_collettivo', 'dissolve', 'sjoin', 'make_valid']),
    ('plenora-io', 'bench_io', [], ['arrow_write', 'arrow_read', 'parquet_write', 'parquet_read']),
)


def medians(document):
    expected = {name for _, _, _, names in CASES for name in names}
    result = {}
    if document['suite'] != SUITE:
        raise ValueError('Baseline incompatibile')
    for row in document['benchmarks']:
        name = row['scenario']
        value = row['median_seconds']
        if name not in expected or name in result or row['repetitions'] != 7:
            raise ValueError('Scenario duplicato, inatteso o numero campioni diverso')
        if name in {n for _, example, _, names in CASES if example.startswith(('bench_filter', 'bench_aggregate', 'bench_joins')) for n in names} and row.get('rows') != 10000:
            raise ValueError('Cardinalita della fixture diversa da 10000')
        if name in {n for _, example, _, names in CASES if example in ('bench_notturno', 'bench_io') for n in names}:
            samples = row.get('samples_seconds', [])
            if len(samples) != 7 or any(isinstance(v, bool) or not math.isfinite(v) or v <= 0 for v in samples):
                raise ValueError('Campioni mancanti o non validi')
            if statistics.median(samples) != value:
                raise ValueError('Mediana diversa dai campioni')
        if isinstance(value, bool) or not math.isfinite(value) or value <= 0:
            raise ValueError('Tempo non positivo o non finito')
        result[name] = value
    if result.keys() != expected:
        raise ValueError('Scenari mancanti')
    return result


PAVIMENTO_S = Decimal('0.001')


def compare(current, previous):
    """Referto, non gate: su runner condivisi la stessa revisione varia del 25-30%
    da una corsa all'altra (IO, 04/12/2026), e un rosso che non distingue il
    rumore da una regressione non e' una misura. La soglia resta come etichetta
    per chi legge il referto; l'esito e' sempre 0 (regola di famiglia 05/12/2026).
    """
    flagged = 0
    for name, value in current.items():
        # Etichetta = +15% E almeno +1 ms: sotto il millisecondo il rumore del
        # runner condiviso supera il 15% anche su codice identico (IO v11.2.0).
        regression = previous is not None and (
            Decimal(str(value)) > Decimal(str(previous[name])) * Decimal('1.15')
            and Decimal(str(value)) - Decimal(str(previous[name])) > PAVIMENTO_S)
        flagged += int(regression)
        delta = 'prima baseline' if previous is None else f'{value / previous[name] - 1:+.1%}; soglia +15% e +1 ms'
        print(f'{name}: {value * 1000:.6f} ms; {delta}; {"REGRESSIONE? (referto, non gate)" if regression else "OK"}', flush=True)
    if flagged:
        print(f'{flagged} misure oltre soglia: referto informativo, nessun rosso', flush=True)
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--previous', type=Path)
    parser.add_argument('--output', type=Path, default=Path('target/bench/current.json'))
    args = parser.parse_args()
    env = dict(os.environ, CARGO_INCREMENTAL='0', RAYON_NUM_THREADS='1')
    rows = []
    for package, example, arguments, names in CASES:
        output = subprocess.check_output(['cargo', 'run', '--release', '--locked', '-p',
            package, '--example', example, '--', *arguments], env=env, text=True)
        records = [json.loads(line) for line in output.splitlines() if line.strip()]
        if [r['scenario'] for r in records] != names:
            raise ValueError(f'{example}: scenari diversi dalla suite fissa')
        rows.extend(records)
    document = dict(suite=SUITE, benchmarks=rows,
        host=dict(platform=platform.platform(), processor=platform.processor()),
        rustc=subprocess.check_output(['rustc', '--version'], text=True).strip(),
        revision=subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip(),
        working_tree_dirty=bool(subprocess.check_output(['git', 'status', '--porcelain'])))
    current = medians(document)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(document, indent=2) + '\n', encoding='utf-8')
    previous = None if args.previous is None else medians(json.loads(args.previous.read_text(encoding='utf-8')))
    return compare(current, previous)


if __name__ == '__main__':
    raise SystemExit(main())
