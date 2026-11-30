"""Una divergenza di contenuto o un caso mancante rende rossa la CI."""
import unittest
from scripts.confronta_equivalenza import compare


class Confronto(unittest.TestCase):
    def test_contenuto_errori_e_copertura(self):
        case = {'case': 'read-ipc', 'content': {'data_sha256': 'abc'}}
        error = {'case': 'error-crs', 'error': {'code': 'CRS_REQUIRED'}}
        self.assertEqual(compare([case, error], [error, case]), [])
        self.assertEqual(compare([case, error], [case]), ['error-crs'])
        self.assertEqual(compare([case], [{**case, 'content': {'data_sha256': 'def'}}]), ['read-ipc'])
        self.assertEqual(compare([error], [{**error, 'error': {'code': 'CLI_USAGE'}}]), ['error-crs'])
        with self.assertRaises(ValueError):
            compare([], [])
        with self.assertRaises(ValueError):
            compare([case, case], [case])
