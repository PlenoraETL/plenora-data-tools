"""Dissolve e sjoin sulle API generiche, con le fixture geometriche dello SDK."""
from __future__ import annotations

import asyncio
import json
from pathlib import Path

import jsonschema
import pyarrow as pa
import pytest
from referencing import Registry, Resource

import plenora_data as pd
from test_qualifica_415 import table as tabella_geometrica


@pytest.fixture
def geometrie() -> pa.Table:
    """La fixture proiettata di qualifica: due poligoni e una geometria nulla."""
    return tabella_geometrica(False, False)


def piano_geo(op: str, config: dict) -> dict:
    return {"version": 1, "inputs": ["t"], "steps": [
        {"out": "o", "op": op, "in": ["t", "t"] if op == "geo.sjoin" else ["t"], "config": config}
    ], "outputs": ["o"]}


@pytest.fixture
def schema_piano(contratti: Path):
    """Schemi locali e contratto adottato, senza accessi alla rete."""
    root = Path(__file__).resolve().parents[4] / "crates" / "plenora-cli" / "schemas"
    schemi = [json.loads((contratti / "data-plan-v1.schema.json").read_text(encoding="utf-8"))]
    schemi += [json.loads((root / name).read_text(encoding="utf-8")) for name in
               ("data-run.schema.json", "dissolve.schema.json", "sjoin.schema.json")]
    registro = Registry().with_resources((s["$id"], Resource.from_contents(s)) for s in schemi)
    for schema in schemi:
        jsonschema.Draft202012Validator.check_schema(schema)
    return jsonschema.Draft202012Validator(schemi[1], registry=registro)


def test_catalogo_e_schemi_collegati_a_data_run(schema_piano) -> None:
    catalogo = pd.catalog()
    for op in ("geo.dissolve", "geo.sjoin"):
        voce = next(k for k in catalogo["kernels"] if k["id"] == op)
        assert voce["status"] == "available"
        assert any(k["id"] == op for k in catalogo["registry"]["operations"])
    for op, config in [("geo.dissolve", {}), ("geo.sjoin", {"predicate": "intersects"})]:
        schema_piano.validate(piano_geo(op, config))
    with pytest.raises(jsonschema.ValidationError):
        schema_piano.validate(piano_geo("geo.sjoin", {"predicate": "dwithin"}))
    with pytest.raises(jsonschema.ValidationError):
        schema_piano.validate(piano_geo("geo.dissolve", {"group_by": "id"}))


@pytest.mark.parametrize("op,config", [
    ("geo.dissolve", {}),
    ("geo.dissolve", {"input_geometry": "g", "group_by": ["id"],
                      "aggregations": [{"column": "id", "function": "sum", "alias": "totale"}]}),
    ("geo.sjoin", {"predicate": "intersects"}),
    ("geo.sjoin", {"predicate": "dwithin", "distance": 0, "join_type": "left",
                   "duplicates": "first", "include_right": True, "right_suffix": "_r",
                   "left_geometry": "g", "right_geometry": "g"}),
])
def test_validate_accetta_sincrono_e_asincrono(geometrie, schema_piano, op, config) -> None:
    piano = piano_geo(op, config)
    schema_piano.validate(piano)
    risultato = pd.validate(piano, {"t": geometrie})
    assert risultato == asyncio.run(pd.avalidate(piano, {"t": geometrie}))
    assert [u["name"] for u in risultato["outputs"]] == ["o"]


@pytest.mark.parametrize("op,config", [
    ("geo.dissolve", {"group_by": ["id", "id"]}),
    ("geo.dissolve", {"aggregations": [{"column": "id", "function": "non_valida"}]}),
    ("geo.dissolve", {"aggregations": [{"column": "id", "function": "quantile"}]}),
    ("geo.sjoin", {"predicate": "dwithin"}),
    ("geo.sjoin", {"predicate": "dwithin", "distance": -1}),
    ("geo.sjoin", {"predicate": "intersects", "distance": 1}),
    ("geo.sjoin", {"predicate": "intersects", "join_type": "right"}),
    ("geo.sjoin", {"predicate": "intersects", "right_prefix": "r_"}),
])
def test_validate_rifiuta_con_errore_tipizzato(geometrie, schema_piano, op, config) -> None:
    piano = piano_geo(op, config)
    with pytest.raises(jsonschema.ValidationError):
        schema_piano.validate(piano)
    with pytest.raises(pd.PlenoraInvalidPlanError) as errore:
        pd.validate(piano, {"t": geometrie})
    assert errore.value.category == "invalid_plan"
    with pytest.raises(pd.PlenoraInvalidPlanError):
        asyncio.run(pd.avalidate(piano, {"t": geometrie}))


def test_run_dissolve_con_aggregati(geometrie) -> None:
    poligoni = geometrie
    piano = piano_geo("geo.dissolve", {"aggregations": [
        {"column": "id", "function": "sum", "alias": "totale"},
        {"column": "id", "function": "count", "alias": "numero"},
    ]})
    risultato = pd.run(piano, {"t": poligoni})
    tabella = risultato.tables["o"]
    assert tabella.num_rows == 1
    assert tabella["totale"].to_pylist() == [6]
    assert tabella["numero"].to_pylist() == [3]
    assert tabella["g"].null_count == 0
    assert risultato.result["steps"][0]["op"] == "geo.dissolve"
    assert asyncio.run(pd.arun(piano, {"t": poligoni})).tables["o"].equals(tabella, check_metadata=True)


def test_run_sjoin_left_first_con_attributi(geometrie) -> None:
    piano = piano_geo("geo.sjoin", {"predicate": "dwithin", "distance": 0,
                      "join_type": "left", "duplicates": "first", "include_right": True})
    risultato = pd.run(piano, {"t": geometrie})
    tabella = risultato.tables["o"]
    assert tabella["id"].to_pylist() == [1, 2, 3]
    assert tabella["__right_index"].to_pylist() == [0, 0, None]
    assert tabella["id_right"].to_pylist() == [1, 1, None]
    assert tabella["g"].to_pylist() == geometrie["g"].to_pylist()
    assert risultato.result["steps"][0]["op"] == "geo.sjoin"
    assert asyncio.run(pd.arun(piano, {"t": geometrie})).tables["o"].equals(tabella, check_metadata=True)
