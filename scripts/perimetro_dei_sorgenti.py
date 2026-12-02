"""Prodotto e prove nei crate, letti dai `mod`: la risposta unica dei gate.

Un file e' prova se sta sotto `crates/<crate>/tests|benches|examples/` oppure
se il `mod` che lo porta sta sotto `#[cfg(test)]`, direttamente o attraverso
un antenato. Tutto il resto sotto `src/` e' prodotto.
"""
from __future__ import annotations

import json
import os
import pathlib
import re

RADICE = pathlib.Path(__file__).resolve().parent.parent

DICHIARAZIONE = re.compile(
    r"^(?P<attributi>(?:\s*#\[[^\]]*\]\s*\n)*)"
    r"\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<nome>[a-z_][a-z0-9_]*)\s*;",
    re.M,
)
E_DI_PROVA = re.compile(r"#\[cfg\((?:all\()?test\b")
INCLUDE = re.compile(r'^\s*include!\("([^"]+\.rs)"\);', re.M)
PER_POSIZIONE = ("tests", "benches", "examples")


def _unique_pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise json.JSONDecodeError("chiave JSON duplicata", "", 0)
        result[key] = value
    return result


def loads(text):
    """Legge un documento JSON rifiutando le chiavi ripetute."""
    return json.loads(text, object_pairs_hook=_unique_pairs)


def _file_del_modulo(genitore: pathlib.Path, nome: str) -> pathlib.Path | None:
    if genitore.name in {"lib.rs", "main.rs", "mod.rs"}:
        cartella = genitore.parent
    else:
        cartella = genitore.parent / genitore.stem
    for candidato in (cartella / f"{nome}.rs", cartella / nome / "mod.rs"):
        if candidato.is_file():
            return candidato
    return None


def classifica(radice_del_crate: pathlib.Path) -> tuple[set[pathlib.Path], set[pathlib.Path]]:
    """I file di prodotto e quelli di prova di un crate, dalla sua radice.

    La visita parte da `lib.rs` o `main.rs` e segue i `mod`. Un modulo
    dichiarato sotto `#[cfg(test)]` mette se stesso e tutta la sua
    discendenza fra le prove.
    """
    prodotto: set[pathlib.Path] = set()
    prove: set[pathlib.Path] = set()
    radici = [
        r for r in (radice_del_crate / "src" / "lib.rs", radice_del_crate / "src" / "main.rs")
        if r.is_file()
    ]
    da_visitare = [(r, False) for r in radici]
    visti: set[pathlib.Path] = set()
    while da_visitare:
        percorso, in_prova = da_visitare.pop()
        if percorso in visti:
            continue
        visti.add(percorso)
        (prove if in_prova else prodotto).add(percorso)
        try:
            testo = percorso.read_text(encoding="utf-8")
        except OSError:
            continue
        # Un `include!("x.rs")` porta il file nel modulo che lo include, con la
        # stessa classe (`catalog_op.rs` in plenora-core).
        for incluso in INCLUDE.finditer(testo):
            candidato = percorso.parent / incluso.group(1)
            if candidato.is_file():
                da_visitare.append((candidato, in_prova))
        for trovata in DICHIARAZIONE.finditer(testo):
            explicit = re.search(r'#\[path\s*=\s*"([^"]+)"\]', trovata.group("attributi"))
            if explicit:
                candidates = [percorso.parent / explicit.group(1)]
                candidates.extend(
                    directory / explicit.group(1)
                    for directory in percorso.parent.iterdir()
                    if directory.is_dir()
                )
                matches = {c.resolve() for c in candidates if c.is_file()}
                figlio = next(iter(matches)) if len(matches) == 1 else None
            else:
                figlio = _file_del_modulo(percorso, trovata.group("nome"))
            if figlio is None:
                continue
            da_visitare.append(
                (figlio, in_prova or bool(E_DI_PROVA.search(trovata.group("attributi"))))
            )
    return prodotto, prove


def file_non_raggiunti(radice_del_crate: pathlib.Path) -> set[pathlib.Path]:
    """I `.rs` di `src/` che la visita dei `mod` non ha toccato: un gate che
    li usa deve diventare rosso invece di classificare per difetto."""
    prodotto, prove = classifica(radice_del_crate)
    tutti = set()
    for cartella, sottocartelle, nomi in os.walk(radice_del_crate / "src"):
        sottocartelle[:] = [s for s in sottocartelle if s != "__pycache__"]
        tutti.update(pathlib.Path(cartella) / n for n in nomi if n.endswith(".rs"))
    return tutti - prodotto - prove


def crates(esclusi: frozenset[str] = frozenset()) -> list[pathlib.Path]:
    return sorted(
        c
        for c in (RADICE / "crates").iterdir()
        if c.is_dir() and (c / "src").is_dir() and c.name not in esclusi
    )
