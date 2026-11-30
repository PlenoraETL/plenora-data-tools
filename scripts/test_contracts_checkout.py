"""Il checkout rifiuta impronte errate e non aggiorna un albero modificato."""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import contracts_checkout as checkout
import genera_manifesto_adozione


class CheckoutTests(unittest.TestCase):
    def test_impronta_e_pulizia_precedono_i_lettori(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache = root / 'target/contratti'
            cache.mkdir(parents=True)
            source = root / 'crates/plenora-cli/adozione.json'
            source.parent.mkdir(parents=True)
            for valid in (True, False):
                source.write_text(json.dumps({'contracts_source': {'revision': 'pin'},
                    'contracts_tree_sha256': hashlib.sha256(b'tree' if valid else b'wrong').hexdigest()}), 'utf-8')
                with patch.object(checkout, 'ROOT', root), patch.object(checkout, 'CHECKOUT', cache), \
                     patch.object(checkout.subprocess, 'check_output', side_effect=[b'pin\n', b'tree']), \
                     patch.object(genera_manifesto_adozione, 'verifica_checkout'):
                    if valid:
                        self.assertEqual(checkout.prepare(), cache)
                    else:
                        with self.assertRaisesRegex(ValueError, 'impronta'):
                            checkout.prepare()
            with patch.object(checkout, 'ROOT', root), patch.object(checkout, 'CHECKOUT', cache), \
                 patch.object(checkout.subprocess, 'check_output', return_value=b'old\n'), \
                 patch.object(checkout.subprocess, 'run') as run, \
                 patch.object(genera_manifesto_adozione, 'verifica_checkout', side_effect=SystemExit('sporco')):
                with self.assertRaises(SystemExit):
                    checkout.prepare()
                run.assert_not_called()


if __name__ == '__main__':
    unittest.main()
