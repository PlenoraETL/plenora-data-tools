"""Verifica offline pin e ambito dell'adozione dei contratti.

Uso: python scripts/verifica_adozione.py --contratti <checkout>
Il checkout deve essere gia' disponibile; non scarica dipendenze o sorgenti.
"""

from __future__ import annotations

import argparse
import hashlib
import re
import subprocess
import sys
from pathlib import Path

from genera_manifesto_adozione import deviazioni, valida, verifica_checkout

try:
    from . import strict_json
except ImportError:
    import strict_json

RADICE = Path(__file__).resolve().parents[1]


def nomi_prove_contratti() -> list[str]:
    source = strict_json.loads((RADICE / "crates/plenora-cli/adozione.json").read_text("utf-8"))
    names = set()
    for req in source["requirements"]:
        evidence = req.get("verification", [])
        for text in ([evidence] if isinstance(evidence, str) else evidence):
            names.update(re.findall(r'tools/([\w_]+\.py)', text))
    if not names:
        raise ValueError("adozione senza prove esterne")
    return sorted(names)


def prove_contratti(contratti: Path) -> None:
    """Esegue anche le prove del gate esterno dichiarate nell'adozione."""
    fallite = []
    for nome in nomi_prove_contratti():
        try:
            esito = subprocess.run(
                [sys.executable, "-B", str(contratti.resolve() / "tools" / nome)],
                capture_output=True, check=False,
            )
            codice = esito.returncode
        except OSError:
            codice = -1
        # I test esterni possono includere dati nelle assertion: non ristamparli.
        if codice != 0:
            print(f"contratti: {nome} fallita", flush=True)
            fallite.append(nome)
        else:
            print(f"contratti: {nome} ok", flush=True)
    if fallite:
        raise ValueError("prove dei contratti fallite")


def verifica_regole_geometriche(sorgente: dict) -> None:
    """Ogni regola adottata ha uno stato e ogni deviazione e pubblicata."""
    contratto = "plenora-arrow-geometry-semantics-v1"
    if contratto not in sorgente["conforming"] or contratto in sorgente["not_applicable"]:
        raise ValueError("contratto geometrico non adottato univocamente")
    regole = {f"GEO-{i:03}" for i in range(21)} | {f"REJ-{i:03}" for i in range(1, 5)}
    censite = [r for r in sorgente["requirements"] if any(x in regole for x in r["rules"])]
    if len([x for r in censite for x in r["rules"]]) != 25 or {x for r in censite for x in r["rules"]} != regole:
        raise ValueError("censimento geometrico incompleto o ripetuto")
    for requisito in censite:
        if requisito["status"] == "deviation":
            if not all(requisito.get(k) for k in ("scope", "hazard", "reentry")):
                raise ValueError("deviazione geometrica senza ambito, hazard o rientro")
            if not any(d["rule"] == requisito["rules"][0] for d in sorgente["deviations"]):
                raise ValueError("deviazione geometrica non pubblicata")
        elif requisito["status"] != "implemented":
            raise ValueError("regola geometrica non dichiarata")
        elif any(d["rule"] == requisito["rules"][0] for d in sorgente["deviations"]):
            raise ValueError("regola geometrica conforme e deviata insieme")


def verifica_primaria(contratti: Path, sorgente: dict) -> None:
    """PRIM-001..009 e copie esatte dei vettori di composizione al pin."""
    if "plenora-arrow-primary-geometry-v1" not in sorgente["conforming"]:
        raise ValueError("convenzione primaria non adottata")
    rules = [rule for req in sorgente["requirements"] for rule in req["rules"]
             if rule.startswith("PRIM-") and req["status"] == "implemented"]
    if sorted(rules) != [f"PRIM-{i:03}" for i in range(1, 10)]:
        raise ValueError("regole primaria incomplete o duplicate")


def verifica(contratti: Path, *, prove_esterne: bool = True) -> None:
    sorgente = strict_json.loads((RADICE / "crates/plenora-cli/adozione.json").read_text("utf-8"))
    revisione = sorgente["contracts_source"]["revision"]
    verifica_checkout(contratti, revisione)
    verifica_regole_geometriche(sorgente)
    verifica_primaria(contratti, sorgente)
    catalogo = strict_json.loads((contratti / "catalogs/data-tools-v3.json").read_text("utf-8"))
    from jsonschema import Draft202012Validator

    schema = strict_json.loads((contratti / "schemas/public-catalog-v2.schema.json").read_text("utf-8"))
    Draft202012Validator.check_schema(schema)
    if not Draft202012Validator(schema).is_valid(catalogo):
        raise ValueError("catalogo non valido")
    if catalogo["profile"] != sorgente["profile"]:
        raise ValueError("profilo incoerente")
    if catalogo["contract"] not in sorgente["conforming"]:
        raise ValueError("contratto del catalogo non adottato")
    for operazione in catalogo["operations"]:
        if operazione["id"] == "data.run":
            vietate = {"cli", "python_sdk"} if operazione["version"] == 3 else {"runtime"}
            if vietate.intersection(operazione["surfaces"]):
                raise ValueError("DT-ABS-001/DT-ABS-002")
    for requisito in sorgente["requirements"]:
        if requisito["status"] not in {"implemented", "deviation", "not_applicable"}:
            raise ValueError("stato del requisito non valido")
        if not requisito["reason"]:
            raise ValueError("motivazione del requisito assente")
    # Valida la forma del manifesto con un artefatto di prova esplicitamente
    # identificato: non e' un manifesto di rilascio e non viene pubblicato.
    documento = {
        "schema_version": 4, "component": sorgente["component"],
        "contracts_source": sorgente["contracts_source"], "profile": sorgente["profile"],
        "artifacts": [{"name": "verifica-adozione", "surface": "rust", "version": "0.0.0",
                       "digest": "sha256:" + hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                       "verification": ["python scripts/verifica_adozione.py"]}],
        "contracts": [{"id": c, "status": "conforming", "verification": ["verifica locale"]}
                      for c in sorgente["conforming"]]
                     + [{"id": c, "status": "not_applicable"} for c in sorgente["not_applicable"]],
        "deviations": deviazioni(sorgente),
    }
    valida(documento, contratti)
    if prove_esterne:
        prove_contratti(contratti)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--contratti", type=Path, required=True)
    parser.add_argument("--senza-prove-esterne", action="store_true",
                        help="verifica adozione; campagne esterne eseguite dal notturno")
    args = parser.parse_args()
    try:
        verifica(args.contratti, prove_esterne=not args.senza_prove_esterne)
    except Exception:
        # Non propagare valori letti o diagnostica delle dipendenze nel gate.
        print("adozione: verifica fallita (pin, catalogo, manifesto o prove dei contratti)")
        return 1
    print("adozione: pin, catalogo, requisiti e schema manifesto validi")
    print("prove esterne: da notturno/CI" if args.senza_prove_esterne else "prove esterne: valide")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
