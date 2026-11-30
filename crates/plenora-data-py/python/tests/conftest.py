"""Supporto della suite SDK installata e schemi dal checkout di famiglia.

PLENORA_DATA_CONTRATTI indica target/contratti, preparato e verificato
con scripts/contracts_checkout.py prima della suite.
"""

from __future__ import annotations

import os
import pathlib
from collections.abc import Callable
from typing import Any

import json_fixture
import jsonschema
import pytest
from referencing import Registry, Resource

VARIABILE = "PLENORA_DATA_CONTRATTI"
SCHEMI = (
    "error-v1.schema.json",
    "capabilities-v2.schema.json",
    "row-diagnostics-v1.schema.json",
    "surface-bindings-v1.schema.json",
)


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line(
        "markers",
        "sonde: usa le sonde private del modulo nativo, che esistono solo nelle "
        "build delle prove (feature Cargo `sonde-di-prova`); sul wheel di "
        "rilascio scripts/verifica_sdk_python.py --rilascio le deseleziona e "
        "ne verifica l'assenza",
    )


@pytest.fixture(scope="session")
def contratti() -> pathlib.Path:
    valore = os.environ.get(VARIABILE)
    if not valore:
        pytest.fail(
            f"{VARIABILE} non impostata: serve la cartella "
            "target/contratti del checkout"
        )
    cartella = pathlib.Path(valore)
    return cartella


def leggi(cartella: pathlib.Path, nome: str) -> Any:
    return json_fixture.loads((cartella / nome).read_text(encoding="utf-8"))


@pytest.fixture(scope="session")
def valida(contratti: pathlib.Path) -> Callable[[str, object], None]:
    """`valida(nome_schema, istanza)`: jsonschema (draft 2020-12) con i
    riferimenti fra gli schemi dei contratti."""
    schemi = {nome: leggi(contratti, "schemas/" + nome) for nome in SCHEMI}
    registro: Registry[Any] = Registry().with_resources(
        (schema["$id"], Resource.from_contents(schema)) for schema in schemi.values()
    )

    def validatore(nome: str, istanza: object) -> None:
        schema = schemi[nome]
        jsonschema.Draft202012Validator.check_schema(schema)
        jsonschema.Draft202012Validator(schema, registry=registro).validate(istanza)

    return validatore
