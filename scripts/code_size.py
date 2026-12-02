"""Quanto codice di **prodotto** c'e', e quanto di prova dentro di esso.

Due numeri separati alla fonte: le righe dentro un modulo `#[cfg(test)]` sono
prove, ovunque stiano, e tutto il resto e' prodotto. I file sotto
`crates/*/tests|benches|examples/` e i moduli dichiarati sotto `#[cfg(test)]`
sono prove per intero e non entrano nel denominatore del tetto
(`scripts/perimetro_dei_sorgenti.py` li distingue leggendo i `mod`).

Il tetto sta in `assurance/registries/code-size-budget.json` con la ragione
del numero: alzarlo e' un commit visibile, che e' tutto cio' che un tetto puo'
garantire. `--misura` stampa i numeri senza verificare.
"""

from __future__ import annotations

import json
import pathlib
import re
import sys

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import perimetro_dei_sorgenti as perimetro  # noqa: E402

RADICE = pathlib.Path(__file__).resolve().parent.parent
BUDGET = RADICE / "assurance" / "registries" / "code-size-budget.json"
APRE_LE_PROVE = re.compile(r"^\s*#\[cfg\((?:all\()?test\b")


def righe_del_file(percorso: pathlib.Path) -> tuple[int, int]:
    """Righe di prodotto e righe di prova in un sorgente: un `#[cfg(test)]`
    inline apre un blocco di prove che finisce dove si chiude la sua graffa."""
    prodotto = 0
    prove = 0
    dentro = False
    graffe = 0
    atteso = False
    for riga in percorso.read_text(encoding="utf-8").splitlines():
        if not dentro and not atteso and APRE_LE_PROVE.match(riga):
            atteso = True
            prove += 1
            continue
        if atteso:
            prove += 1
            graffe += riga.count("{") - riga.count("}")
            if "{" in riga:
                atteso = False
                dentro = True
            elif ";" in riga:
                atteso = False
            continue
        if dentro:
            prove += 1
            graffe += riga.count("{") - riga.count("}")
            if graffe <= 0:
                dentro = False
            continue
        prodotto += 1
    return prodotto, prove


def sorgenti() -> list[pathlib.Path]:
    trovati: list[pathlib.Path] = []
    for crate in perimetro.crates():
        persi = perimetro.file_non_raggiunti(crate)
        if persi:
            raise SystemExit(
                f"{crate.name}: la visita dei `mod` non raggiunge "
                f"{sorted(p.name for p in persi)}: un file che non e' ne' prodotto ne' prove "
                "non entra in nessuno dei due conti."
            )
        prodotto, _ = perimetro.classifica(crate)
        trovati.extend(prodotto)
    return sorted(trovati)


def misura() -> dict[str, int]:
    prodotto = 0
    prove = 0
    file = sorgenti()
    for percorso in file:
        p, t = righe_del_file(percorso)
        prodotto += p
        prove += t
    return {"prodotto": prodotto, "prove_nei_sorgenti": prove, "file": len(file)}


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    corrente = misura()
    if "--misura" in argv:
        print(json.dumps(corrente))
        return 0
    registro = perimetro.loads(BUDGET.read_text(encoding="utf-8"))
    tetto = registro["tetto"]["righe_di_prodotto"]
    if corrente["prodotto"] > tetto:
        print(
            f"il prodotto misura {corrente['prodotto']} righe e il tetto ne ammette {tetto}. "
            f"Alzare il tetto e' una decisione da scrivere in "
            f"`{BUDGET.relative_to(RADICE).as_posix()}` con la sua ragione.",
            file=sys.stderr,
        )
        return 1
    print(
        f"dimensione verificata: {corrente['prodotto']} righe di prodotto su un tetto di {tetto} "
        f"({tetto - corrente['prodotto']} di margine), piu' {corrente['prove_nei_sorgenti']} righe di "
        f"prove dentro i sorgenti, su {corrente['file']} file."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
