"""Tag divergenti e changelog non datati bloccano il rilascio."""
import unittest
from verifica_tag import note


class TagTests(unittest.TestCase):
    def test_note_esatte(self):
        self.assertEqual(note('v7.0.0', '7.0.0', '## [7.0.0] - 2026-11-29\n\nCorrezioni.\n## [6.0.0] - 2026-10-01\nAltro.\n'), 'Correzioni.\n')

    def test_tag_data_e_voce_rifiutati(self):
        for tag, text in [('v6.0.0', '## [7.0.0] - 2026-11-29\nNote.'),
                          ('v7.0.0', '## [7.0.0] - non rilasciata\nNote.'),
                          ('v7.0.0', '## [7.0.0] - 2026-02-30\nNote.'),
                          ('v7.0.0', '## [6.0.0] - 2026-11-29\nNote.')]:
            with self.subTest(tag=tag, text=text), self.assertRaises(ValueError):
                note(tag, '7.0.0', text)
