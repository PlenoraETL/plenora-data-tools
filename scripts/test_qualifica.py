"""Errori di processo e perimetro del comando di qualifica."""
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import qualifica


class QualificaTests(unittest.TestCase):
    def test_exit_code_non_zero_conservato(self):
        with tempfile.TemporaryDirectory() as directory:
            with patch.object(qualifica.subprocess, 'run', return_value=SimpleNamespace(returncode=17)):
                self.assertEqual(qualifica.esegui(['comando'], Path(directory) / 'log', {}, 1), 17)

    def test_assenza_e_timeout_non_sono_verdi(self):
        for error in (FileNotFoundError('strumento assente'), subprocess.TimeoutExpired(['comando'], 1)):
            with self.subTest(error=type(error).__name__), tempfile.TemporaryDirectory() as directory:
                log = Path(directory) / 'log'
                with patch.object(qualifica.subprocess, 'run', side_effect=error):
                    self.assertNotEqual(qualifica.esegui(['comando'], log, {}, 1), 0)
                self.assertTrue(log.read_text('utf-8'))

    def test_suite_intera_e_sdk_nel_piano_locale(self):
        gates = {gate['gate']: gate for gate in qualifica.piano()}
        self.assertEqual(gates['rust/suite']['comando'],
                         ['cargo', 'test', '--workspace', '--locked', '--no-fail-fast'])
        self.assertIsNone(gates['sdk/wheel-native']['motivo'])
        self.assertFalse(any(name.startswith('rigenera/') for name in gates))
        deferred = [gate for gate in gates.values() if gate['motivo']]
        self.assertTrue(deferred)
        self.assertTrue(all(gate['comando'] for gate in deferred))

    def test_rigenerazione_non_riscrive_prodotto_o_oracoli(self):
        commands = [gate['comando'][1:] for gate in qualifica.piano(True)
                    if gate['gate'].startswith('rigenera/')]
        self.assertEqual(commands, [])


if __name__ == '__main__':
    unittest.main()
