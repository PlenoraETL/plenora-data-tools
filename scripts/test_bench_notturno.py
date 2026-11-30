"""Il confronto non perde casi e tratta il confine decimale esattamente."""
import contextlib
import copy
import io
import unittest

from bench_notturno import CASES, SUITE, compare, medians


class BenchNotturno(unittest.TestCase):
    def document(self):
        return dict(suite=SUITE, benchmarks=[dict(scenario=name, repetitions=7,
            median_seconds=1.0, rows=10000, samples_seconds=[1.0] * 7) for _, _, _, names in CASES for name in names])

    def test_confine_decimale(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(compare({'caso': 1.15}, {'caso': 1}), 0)
            self.assertEqual(compare({'caso': 1.150000001}, {'caso': 1}), 1)
            # Sotto il pavimento assoluto (1 ms) il +15% e' rumore, non regressione.
            self.assertEqual(compare({'caso': 0.0019}, {'caso': 0.001}), 0)
            self.assertEqual(compare({'caso': 0.00201}, {'caso': 0.001}), 1)
            self.assertEqual(compare({'caso': 1}, None), 0)

    def test_campioni_incompleti_e_tempi_invalidi(self):
        valid = self.document()
        self.assertEqual(len(medians(valid)), 24)
        for value in [True, 0, -1, float('nan'), float('inf')]:
            invalid = copy.deepcopy(valid)
            invalid['benchmarks'][0]['median_seconds'] = value
            with self.assertRaises(ValueError):
                medians(invalid)
        for rows in [valid['benchmarks'][:-1], valid['benchmarks'] * 2]:
            with self.assertRaises(ValueError):
                medians(dict(suite=SUITE, benchmarks=rows))

    def test_cardinalita_e_campioni(self):
        for name, field, value in [("filter_num_eq", "rows", 1), ("geo_unario", "samples_seconds", []), ("arrow_read", "samples_seconds", [2.] * 7)]:
            invalid = self.document()
            next(row for row in invalid["benchmarks"] if row["scenario"] == name)[field] = value
            with self.assertRaises(ValueError):
                medians(invalid)

    def test_suite_e_ripetizioni(self):
        invalid = self.document()
        invalid['suite'] = 'altra'
        with self.assertRaises(ValueError):
            medians(invalid)
        invalid = self.document()
        invalid['benchmarks'][0]['repetitions'] = 1
        with self.assertRaises(ValueError):
            medians(invalid)


if __name__ == '__main__':
    unittest.main()
