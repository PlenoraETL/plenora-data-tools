"""La policy esterna non accetta file alterati o un elenco incompleto."""
from pathlib import Path
import shutil
import tempfile
import unittest
import verifica_policy


class PolicyTests(unittest.TestCase):
    def test_snapshot_corrente(self):
        verifica_policy.check()

    def test_corruzione_e_mancanza(self):
        for name in ('controlla_dipendenze.py', 'plenora-dependencies.toml', 'snapshot.sha256'):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                folder = root / '.ci/plenora-dependencies'
                shutil.copytree(verifica_policy.ROOT / '.ci/plenora-dependencies', folder)
                (folder / name).write_bytes(b'')
                with self.assertRaises(ValueError):
                    verifica_policy.check(root)
