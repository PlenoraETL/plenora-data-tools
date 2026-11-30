"""Verifica offline pin, copie esatte e ambito dell'adozione dei contratti.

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
    folder = RADICE / "crates/plenora-kernels-table/tests/riferimenti"
    provenance = strict_json.loads((folder / "primary-composition-provenienza.json").read_text("utf-8"))
    revision = sorgente["contracts_source"]["revision"]
    if provenance["commit"] != revision:
        raise ValueError("pin composizione primaria incoerente")
    prefix = "vectors/primary-composition-v1"
    names = subprocess.run(["git", "-C", str(contratti), "ls-tree", "-r", "--name-only",
                            revision, prefix], capture_output=True, check=True, text=True).stdout.splitlines()
    if {Path(n).name for n in names} != set(provenance["file"]):
        raise ValueError("inventario composizione primaria incoerente")
    if {p.name for p in (folder / "primary-composition-v1").iterdir()} != set(provenance["file"]):
        raise ValueError("copie composizione primaria incomplete")
    for name in names:
        original = subprocess.run(["git", "-C", str(contratti), "show", f"{revision}:{name}"],
                                  capture_output=True, check=True).stdout
        copy = (folder / "primary-composition-v1" / Path(name).name).read_bytes()
        if copy != original or hashlib.sha256(copy).hexdigest() != provenance["file"][Path(name).name]:
            raise ValueError("vettore primaria o digest incoerente")


def verifica_delta(contratti: Path, sorgente: dict) -> None:
    """Ogni file cambiato fra i pin ha una classificazione motivata."""
    delta = sorgente["contract_delta"]
    if delta["to"] != sorgente["contracts_source"]["revision"]:
        raise ValueError("pin del censimento incoerente")
    names = subprocess.run(
        ["git", "-C", str(contratti), "diff", "--name-only", delta["from"], delta["to"]],
        capture_output=True, check=True, text=True,
    ).stdout.splitlines()
    entries = delta["files"]
    if len(entries) != len(names) or {e["file"] for e in entries} != set(names):
        raise ValueError("censimento del delta incompleto o duplicato")
    for entry in entries:
        group = delta["groups"][entry["classification"]]
        if group["status"] not in {"adottata", "non applicabile", "deviazione"}:
            raise ValueError("stato del delta sconosciuto")
        required = ("scope", "evidence")
        if group["status"] == "deviazione":
            required += ("rule", "hazard", "reentry")
        if not all(group.get(key) for key in required):
            raise ValueError("classificazione del delta senza motivazione")


def verifica_pin_manifesti(radice: Path, revisione: str) -> None:
    """Ogni manifesto del checkout adotta lo stesso pin della famiglia."""
    nomi = subprocess.run(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "--", "*.json"], cwd=radice,
        capture_output=True, check=True, text=True,
    ).stdout.splitlines()
    rimossi = set(subprocess.run(
        ["git", "ls-files", "--deleted", "--", "*.json"], cwd=radice,
        capture_output=True, check=True, text=True,
    ).stdout.splitlines())
    for nome in sorted(set(nomi) - rimossi):
        testo = (radice / nome).read_text("utf-8")
        if '"contracts_source"' not in testo:
            continue
        documento = strict_json.loads(testo)
        if isinstance(documento, dict) and "contracts_source" in documento:
            if documento["contracts_source"].get("revision") != revisione:
                raise ValueError("pin dei manifesti incoerente")


def verifica(contratti: Path, *, prove_esterne: bool = True) -> None:
    sorgente = strict_json.loads((RADICE / "crates/plenora-cli/adozione.json").read_text("utf-8"))
    revisione = sorgente["contracts_source"]["revision"]
    verifica_pin_manifesti(RADICE, revisione)
    verifica_checkout(contratti, revisione)
    verifica_delta(contratti, sorgente)
    cartella = RADICE / "crates/plenora-cli/tests/fixtures/contratti"
    provenienza = strict_json.loads((cartella / "provenienza.json").read_text("utf-8"))
    if provenienza["commit"] != revisione:
        raise ValueError("pin di provenienza incoerente")
    if {p.name for p in cartella.iterdir()} != set(provenienza["file"]) | {"provenienza.json"}:
        raise ValueError("inventario delle copie incoerente")
    for nome, (percorso, digest) in provenienza["file"].items():
        originale = subprocess.run(
            ["git", "-C", str(contratti), "show", f"{revisione}:{percorso}"],
            capture_output=True, check=True,
        ).stdout
        copia = (cartella / nome).read_bytes()
        if copia != originale or hashlib.sha256(copia).hexdigest() != digest:
            raise ValueError("copia dei contratti o digest incoerente")
    geometria = RADICE / "crates/plenora-cli/tests/fixtures/arrow-data-v1"
    prova = strict_json.loads((geometria / "provenienza.json").read_text("utf-8"))
    if prova["commit"] != revisione:
        raise ValueError("pin dei vettori geometrici incoerente")
    originali = subprocess.run(
        ["git", "-C", str(contratti), "ls-tree", "-r", "--name-only", revisione,
         "vectors/arrow-data-v1"], capture_output=True, check=True, text=True,
    ).stdout.splitlines()
    nomi = {Path(nome).name for nome in originali}
    if nomi != set(prova["file"]) or {p.name for p in geometria.iterdir()} != nomi | {"provenienza.json"}:
        raise ValueError("inventario dei vettori geometrici incoerente")
    for percorso in originali:
        nome = Path(percorso).name
        originale = subprocess.run(
            ["git", "-C", str(contratti), "show", f"{revisione}:{percorso}"],
            capture_output=True, check=True,
        ).stdout
        copia = (geometria / nome).read_bytes()
        if copia != originale or hashlib.sha256(copia).hexdigest() != prova["file"][nome]:
            raise ValueError("vettore geometrico o digest incoerente")
    verifica_regole_geometriche(sorgente)
    verifica_primaria(contratti, sorgente)
    catalogo = strict_json.loads((cartella / "data-tools-v3.json").read_text("utf-8"))
    from jsonschema import Draft202012Validator

    schema = strict_json.loads((cartella / "public-catalog-v2.schema.json").read_text("utf-8"))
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
    for relativo in ["scripts/verifica_cli_contratti.py", ".github/workflows/ci.yml",
                     ".github/workflows/release.yml"]:
        if revisione not in (RADICE / relativo).read_text("utf-8"):
            raise ValueError("pin del gate incoerente")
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
        print("adozione: verifica fallita (pin, copie, catalogo, manifesto o prove dei contratti)")
        return 1
    print("adozione: pin, copie SHA-256, catalogo, requisiti e schema manifesto validi")
    print("prove esterne: da notturno/CI" if args.senza_prove_esterne else "prove esterne: valide")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
