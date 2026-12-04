"""Verifica fixture indipendenti, pin e collegamenti dei gate.
"""

import argparse
import ast
import hashlib
import re
import sys
import tomllib

from fonti_prove import ROOT, target_fuzz, unici
import strict_json






def workflow_events(source):
    # Forma canonica dei workflow del repository. Forme diverse richiedono
    # un adattamento esplicito, non vengono interpretate come elenchi vuoti.
    match = re.search(r'^on:\n((?:[ \t].*\n|\n|#.*\n)+)', source, re.M)
    if not match:
        raise ValueError("workflow: blocco on non riconosciuto")
    return unici(re.findall(r'^  ([a-z_]+):', match[1], re.M), "eventi workflow")








def verifica_fuzz(root):
    expected = target_fuzz(root)
    source = (root / ".github/workflows/notturno.yml").read_text("utf-8")
    match = re.search(r'^        target:\n((?:          - [\w]+\n)+)', source, re.M)
    if not match or unici(re.findall(r'- (\w+)', match[1]), "matrice fuzz") != expected:
        raise ValueError("matrice fuzz diversa dai binari del manifest")
    # Il generatore deve produrre semi per ciascun target, senza target fantasma.
    names = set()
    for name in ("genera_corpus_fuzz.py", "corpus_definizioni_crs.py"):
        tree = ast.parse((root / "scripts" / name).read_text("utf-8"))
        for node in ast.walk(tree):
            if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr == "salva":
                if not node.args or not isinstance(node.args[0], ast.Constant):
                    raise ValueError("target corpus non letterale: aggiornare la verifica")
                names.add(node.args[0].value)
    if names != set(expected):
        raise ValueError("target corpus diversi dai binari del manifest")




def verifica_copie(root):
    errors = []
    for path in sorted((root / "crates").rglob("*provenienza.json"),
                       key=lambda p: p.relative_to(root).as_posix()):
        doc = strict_json.loads(path.read_text("utf-8"))
        entries = doc.get("file", doc.get("files"))
        if entries is None:
            continue  # Rapporti storici, non manifesti di copie locali.
        folder = path.parent
        if path.name == "provenienza.json":
            actual = {p.name for p in folder.iterdir() if p.is_file() and p != path}
            if actual != set(entries):
                errors.append(f"{path.relative_to(root).as_posix()}: inventario copie")
        for name, value in entries.items():
            digest = value[-1] if isinstance(value, list) else value
            copy = folder / name
            if not copy.is_file() or hashlib.sha256(copy.read_bytes()).hexdigest() != digest:
                errors.append(f"{path.relative_to(root).as_posix()}: digest copia")
    if errors:
        raise ValueError("; ".join(errors))


def verifica_copertura(root):
    budget = strict_json.loads((root / "scripts/coverage_budget.json").read_text("utf-8"))
    manifest = tomllib.loads((root / "Cargo.toml").read_text("utf-8"))
    members = manifest["workspace"]["members"]
    actual = set()
    for pattern in members:
        for member in root.glob(pattern):
            if (member / "src").is_dir():
                actual.add(member.relative_to(root).as_posix() + "/src/")
    surfaces = budget["surfaces"]
    covered = surfaces["rust_product"]["sources"] + surfaces["python_binding"]["sources"]
    if len(covered) != len(set(covered)) or set(covered) != actual:
        raise ValueError("copertura: sorgenti diverse dai membri del workspace")


def verifica_ci(root):
    ci = (root / ".github/workflows/ci.yml").read_text("utf-8")
    if "pull_request" not in workflow_events(ci):
        raise ValueError("gate senza trigger PR")
    trigger = ci.split("  pull_request:", 1)[1].split("\n\n", 1)[0]
    if re.search(r'\b(?:paths|paths-ignore|branches|branches-ignore):', trigger):
        raise ValueError("gate PR filtrato")
    import yaml
    jobs = yaml.safe_load(ci)['jobs']
    # Windows ed equivalenza vivono nel notturno (regola di famiglia 05/12/2026).
    if set(jobs) != {'qualifica'}:
        raise ValueError('job CI diversi dalla sola qualifica Linux')
    notturno = yaml.safe_load((root / ".github/workflows/notturno.yml").read_text("utf-8"))['jobs']
    if not {'windows', 'equivalenza-linux', 'equivalenza'} <= set(notturno):
        raise ValueError('notturno senza windows ed equivalenza')
    for job in (jobs["qualifica"], notturno["windows"]):
        steps = [step for step in job['steps'] if step.get('run') == 'python scripts/qualifica.py --solo-verifica']
        if len(steps) != 1 or 'if' in steps[0]:
            raise ValueError('comando unico non incondizionato')
    for path in sorted((root / ".github/workflows").glob("*.yml"), key=lambda p: p.name):
        text = path.read_text("utf-8")
        workflow_events(text)
        for script in re.findall(r'\b(?:python|python3)\s+(scripts/[\w.-]+\.py)', text):
            if not (root / script).is_file():
                raise ValueError("workflow richiama uno script assente")
        if "matrix:" in text and "fail-fast: false" not in text:
            raise ValueError("matrice workflow senza raccolta completa")






def verifica_evidenze(root):
    source = strict_json.loads((root / "crates/plenora-cli/adozione.json").read_text("utf-8"))
    def strings(value):
        if isinstance(value, str):
            yield value
        elif isinstance(value, list):
            for item in value:
                yield from strings(item)
        elif isinstance(value, dict):
            for key, item in value.items():
                if key in {"verification", "evidence"}:
                    yield from strings(item)
                elif isinstance(item, (dict, list)):
                    yield from strings(item)
    for text in strings(source):
        for relative in re.findall(r'\b((?:crates|scripts|docs|tests)/[\w./-]+\.(?:rs|py|md))', text):
            path = root / relative
            if relative.startswith("tests/") and not path.is_file():
                path = root / "crates/plenora-cli" / relative
            if not path.is_file():
                raise ValueError("evidenza locale assente: " + relative)


def check(root=ROOT):
    errors = []
    for function in (verifica_fuzz, verifica_copie, verifica_copertura, verifica_ci,
                     verifica_evidenze):
        try:
            function(root)
        except (ValueError, KeyError, IndexError, OSError) as error:
            errors.append(f"{function.__name__}: {error}")
    return errors


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    args = parser.parse_args()
    problems = check()
    print("\n".join(problems) if problems else "fonti delle prove: OK")
    sys.exit(bool(problems))
