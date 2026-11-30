"""Il gate locale esegue le prove esterne e rifiuta ogni loro fallimento."""

import contextlib
import io
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

import genera_manifesto_adozione
import verifica_adozione


class BytecodeNelCheckoutTests(unittest.TestCase):
    def test_i_lettori_del_checkout_non_scrivono_pyc(self):
        """Chi importa dal checkout fissato non deve scrivervi i .pyc.

        Un __pycache__ lasciato nel checkout e' stato dei file che
        verifica_checkout rifiuta, a ragione: il rilascio della 3.0.0 e'
        fallito proprio cosi'. L'interprete va messo in dont_write_bytecode
        dal modulo stesso, non dal chiamante che puo' dimenticarsi il -B.
        """
        for modulo in ("verifica_cli_contratti", "genera_manifesto_adozione"):
            with self.subTest(modulo=modulo):
                esito = subprocess.run(
                    [sys.executable, "-c",
                     f"import {modulo}, sys; raise SystemExit(0 if sys.dont_write_bytecode else 1)"],
                    cwd=Path(__file__).parent, check=False,
                )
                self.assertEqual(esito.returncode, 0)


class VerificaCheckoutTests(unittest.TestCase):
    """Le prove del pin eseguono il worktree, i digest leggono i blob.

    HEAD giusto non basta: un file modificato o aggiunto nel checkout farebbe
    eseguire al gate prove diverse da quelle adottate, con i digest ancora
    verdi perche' letti da Git.
    """

    def esiti(self, stato: str, voci: str = "H tools/validate_specs.py\n",
              monitor: str = "H tools/validate_specs.py\n"):
        return [
            subprocess.CompletedProcess([], 0, "abc\n", ""),
            subprocess.CompletedProcess([], 0, stato, ""),
            subprocess.CompletedProcess([], 0, voci, ""),
            subprocess.CompletedProcess([], 0, monitor, ""),
        ]

    def test_un_worktree_sporco_ferma_il_gate(self):
        for stato in (
            " M tools/validate_specs.py\n",  # tracciato modificato
            "?? tools/ombra.py\n",  # aggiunto
            "!! tools/__pycache__/\n",  # ignorato: Python legge i .pyc anche con -B
        ):
            with self.subTest(stato=stato):
                with patch.object(
                    genera_manifesto_adozione.subprocess, "run",
                    side_effect=self.esiti(stato),
                ):
                    with self.assertRaises(SystemExit):
                        genera_manifesto_adozione.verifica_checkout(Path("contratti"), "abc")

    def test_i_bit_dell_indice_non_nascondono_modifiche(self):
        for voci in ("h tools/validate_specs.py\n", "S tools/messages.py\n"):
            with self.subTest(voci=voci):
                with patch.object(
                    genera_manifesto_adozione.subprocess, "run",
                    side_effect=self.esiti("", voci),
                ):
                    with self.assertRaises(SystemExit):
                        genera_manifesto_adozione.verifica_checkout(Path("contratti"), "abc")

    def test_il_bit_fsmonitor_non_nasconde_modifiche(self):
        with patch.object(
            genera_manifesto_adozione.subprocess, "run",
            side_effect=self.esiti("", monitor="h tools/validate_specs.py\n"),
        ):
            with self.assertRaises(SystemExit):
                genera_manifesto_adozione.verifica_checkout(Path("contratti"), "abc")

    def test_un_worktree_pulito_passa(self):
        with patch.object(
            genera_manifesto_adozione.subprocess, "run", side_effect=self.esiti("\n"),
        ):
            genera_manifesto_adozione.verifica_checkout(Path("contratti"), "abc")

    def test_lo_stato_si_chiede_a_git_senza_sconti(self):
        """Le configurazioni locali non devono poter nascondere nulla.

        `--untracked-files=all` vince su `status.showUntrackedFiles=no` e
        `--ignored=matching` mostra anche cio' che `.gitignore` o
        `core.excludesFile` escluderebbero: senza i due flag, proprio il
        modulo aggiunto che il controllo cerca resterebbe invisibile.
        """
        with patch.object(
            genera_manifesto_adozione.subprocess, "run", side_effect=self.esiti(""),
        ) as run:
            genera_manifesto_adozione.verifica_checkout(Path("contratti"), "abc")
        comando = run.call_args_list[1].args[0]
        self.assertIn("--untracked-files=all", comando)
        self.assertIn("--ignored=matching", comando)
        # Le strutture di accelerazione non si consultano: una cache stantia
        # o bugiarda farebbe credere pulito un file modificato.
        self.assertIn("core.fsmonitor=false", comando)
        self.assertIn("core.untrackedCache=false", comando)
        self.assertIn("ls-files", run.call_args_list[2].args[0])
        self.assertIn("-v", run.call_args_list[2].args[0])
        self.assertIn("-f", run.call_args_list[3].args[0])


class ProveContrattiTests(unittest.TestCase):
    def test_esegue_tutte_le_prove_dichiarate(self):
        with patch.object(verifica_adozione.subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 0)
            with contextlib.redirect_stdout(io.StringIO()):
                verifica_adozione.prove_contratti(Path("contratti"))
        self.assertEqual(
            [Path(call.args[0][-1]).name for call in run.call_args_list],
            verifica_adozione.nomi_prove_contratti(),
        )

    def test_ogni_fallimento_arrossa_il_gate_dopo_tutte_le_prove_senza_dati(self):
        nomi = verifica_adozione.nomi_prove_contratti()
        for posizione in range(len(nomi)):
            with self.subTest(posizione=posizione):
                risultati = [subprocess.CompletedProcess([], 0)] * len(nomi)
                risultati[posizione] = subprocess.CompletedProcess([], 1, b"SEGRETO", b"SEGRETO")
                output = io.StringIO()
                with patch.object(verifica_adozione.subprocess, "run", side_effect=risultati) as run:
                    with contextlib.redirect_stdout(output):
                        with self.assertRaisesRegex(ValueError, "^prove dei contratti fallite$"):
                            verifica_adozione.prove_contratti(Path("contratti"))
                self.assertEqual(run.call_count, len(nomi))
                self.assertNotIn("SEGRETO", output.getvalue())


class DeltaTests(unittest.TestCase):
    def test_censimento_chiuso(self):
        import copy
        source = {"contracts_source": {"revision": "new"}, "contract_delta": {
            "from": "old", "to": "new", "groups": {"g": {
                "status": "adottata", "scope": "regola", "evidence": "prova"}},
            "files": [{"file": "a", "classification": "g"}]}}
        with patch.object(verifica_adozione.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "a\n")):
            verifica_adozione.verifica_delta(Path("contracts"), source)
            for entries in ([], source["contract_delta"]["files"] * 2,
                            [{"file": "b", "classification": "g"}]):
                bad = copy.deepcopy(source)
                bad["contract_delta"]["files"] = entries
                with self.assertRaises(ValueError):
                    verifica_adozione.verifica_delta(Path("contracts"), bad)
            bad = copy.deepcopy(source)
            bad["contract_delta"]["groups"]["g"]["status"] = "deviazione"
            with self.assertRaises(ValueError):
                verifica_adozione.verifica_delta(Path("contracts"), bad)


if __name__ == "__main__":
    unittest.main()


class CensimentoGeometricoTests(unittest.TestCase):
    def sorgente(self):
        import json
        return json.loads((verifica_adozione.RADICE / "crates/plenora-cli/adozione.json").read_text("utf-8"))

    def test_censimento_completo(self):
        verifica_adozione.verifica_regole_geometriche(self.sorgente())

    def test_regola_mancante_o_ripetuta(self):
        for ripetuta in (False, True):
            sorgente = self.sorgente()
            requisito = next(r for r in sorgente["requirements"] if r["rules"] == ["GEO-001"])
            if ripetuta:
                sorgente["requirements"].append(requisito)
            else:
                sorgente["requirements"].remove(requisito)
            with self.assertRaises(ValueError):
                verifica_adozione.verifica_regole_geometriche(sorgente)

    def test_deviazione_non_pubblicata_o_senza_rientro(self):
        for chiave in ("scope", "hazard", "reentry", "deviations"):
            sorgente = self.sorgente()
            requisito = next(r for r in sorgente["requirements"] if r["rules"] == ["GEO-004"])
            if chiave == "deviations":
                sorgente[chiave] = []
            else:
                requisito.pop(chiave)
            with self.assertRaises(ValueError):
                verifica_adozione.verifica_regole_geometriche(sorgente)

    def test_contratto_non_adottato(self):
        sorgente = self.sorgente()
        sorgente["conforming"].remove("plenora-arrow-geometry-semantics-v1")
        with self.assertRaises(ValueError):
            verifica_adozione.verifica_regole_geometriche(sorgente)


class PrimariaTests(unittest.TestCase):
    def test_convenzione_o_regola_mancante(self):
        import json
        source = json.loads((verifica_adozione.RADICE / "crates/plenora-cli/adozione.json").read_text("utf-8"))
        source["conforming"].remove("plenora-arrow-primary-geometry-v1")
        with self.assertRaisesRegex(ValueError, "convenzione primaria"):
            verifica_adozione.verifica_primaria(Path("non-letto"), source)
        source["conforming"].append("plenora-arrow-primary-geometry-v1")
        req = next(r for r in source["requirements"] if "PRIM-001" in r["rules"])
        req["rules"].remove("PRIM-006")
        with self.assertRaisesRegex(ValueError, "regole primaria"):
            verifica_adozione.verifica_primaria(Path("non-letto"), source)


class PinManifestiTests(unittest.TestCase):
    def test_un_secondo_manifesto_non_puo_adottare_un_altro_pin(self):
        import json
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for revision in ("famiglia", "altro"):
                for name, pin in (("adozione.json", "famiglia"), ("manifesto.json", revision)):
                    (root / name).write_text(json.dumps({"contracts_source": {"revision": pin}}), "utf-8")
                with patch.object(verifica_adozione.subprocess, "run", side_effect=[
                                  subprocess.CompletedProcess([], 0, "adozione.json\nmanifesto.json\n"),
                                  subprocess.CompletedProcess([], 0, "")]):
                    if revision == "famiglia":
                        verifica_adozione.verifica_pin_manifesti(root, "famiglia")
                    else:
                        with self.assertRaisesRegex(ValueError, "pin dei manifesti incoerente"):
                            verifica_adozione.verifica_pin_manifesti(root, "famiglia")
