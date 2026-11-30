# plenora-data-tools2

Kernel tabellari e geografici su Arrow `RecordBatch`, in Rust puro: tabelle
in ingresso, una trasformazione, tabelle in uscita.

Deriva da `plenora-data-tools` al commit `190c493` (fase 1 di un successore
semplificato). I nomi dei crate sono rimasti quelli, così le correzioni del
progetto d'origine si portano qui senza rinomine.

## Che cosa c'è

| crate | contenuto |
| --- | --- |
| `plenora-core` | re-export Arrow, `PlenoraError`, limiti, catalogo delle operazioni, contratti dati, contratto CRS fail-closed e riproiezione fra i CRS integrati ([«Riproiezione»](docs/riproiezione.md#riproiezione)), politica dei panici |
| `plenora-kernels-table` | kernel tabellari (filtri, ordinamenti, aggregazioni, join, espressioni, date, stringhe, qualità), tutti in memoria |
| `plenora-kernels-geo` | kernel geografici su `geo::Geometry` e adapter GeoArrow-WKB; `rust_backend` per `geo.make_valid`, `geo.polygonize` e `geo.split` senza GEOS, e i controlli di precisione della griglia degli overlay (`rust_backend::griglia`); `riproiezione` per `geo.reproject` senza PROJ |
| `plenora-pipeline` | runner minimo: piano SSA di operazioni tabellari e geo, validazione senza dati, esecuzione su tabelle intere con byte vivi contati per allocazione e budget di memoria per passo ([«Runner»](docs/runner.md#runner)) |
| `plenora-io` | tabelle da e verso file: Arrow IPC (file e stream), Parquet, GeoParquet 1.1; scrittura atomica; un piano da file a file ([«File»](docs/file.md#file)) |
| `plenora-cli` | la CLI pubblica `plenora-data` (CLI 2.0 di `plenora-contracts`: `catalog`, `describe`, `validate`, `run`, `capabilities`) e la stessa superficie in Rust ([«CLI `plenora-data`»](docs/cli.md#cli-plenora-data)) |
| `plenora-data-py` | l'SDK Python `plenora-data` (`plenora_data`): le stesse operazioni su tabelle PyArrow o file ([«SDK Python»](#sdk-python)) |
| `vendor/` | `geo` (con il porting a `i_overlay` 9.0.0), `wkt` e `parquet` (il protocollo thrift che non girava a vuoto su file malformati) con le patch di `patches/` (provenienza in `vendor/*/PROVENANCE*.md`). Sono pacchetti con nome proprio (`plenora-geo`, `plenora-wkt`, `plenora-parquet`), non `[patch.crates-io]`: valgono anche per chi dipende dai crate di data-tools per percorso o git (prova: `crates/plenora-cli/tests/consumatore_esterno.rs`) |

## Che cosa non c'è ancora

- **Risoluzione CRS fuori tabella**: senza PROJ `resolve_crs` risolve solo
  gli identificatori e i PROJJSON equivalenti della tabella integrata
  ([«CRS integrati»](docs/crs.md#crs-integrati)); un codice fuori tabella fallisce
  chiuso con `CRS_NOT_BUILTIN`, una definizione WKT, WKT2 o
  proj-string con `CRS_BACKEND_UNAVAILABLE`, e un CRS così entra solo già
  risolto dal chiamante.

Engine, CLI, isolamento e protocollo del progetto d'origine non sono stati
portati: la CLI `plenora-data` è nuova, scritta sui contratti pubblici
([«CLI `plenora-data`»](docs/cli.md#cli-plenora-data)).

La CI esegue `scripts/qualifica.py --solo-verifica` su Ubuntu e Windows
a ogni push su main e PR. Il notturno settimanale raccoglie le prove pesanti;
il tag avvia CI e notturno nello stesso run prima di pubblicare gli artefatti.
Processo e limiti delle verifiche sono in [ENGINEERING](docs/ENGINEERING.md)
e [RELEASE](docs/RELEASE.md). Il catalogo corrente si legge dal binario.

## Le operazioni

Il riferimento delle operazioni del catalogo è
[`docs/operazioni.md`](docs/operazioni.md): una scheda per operazione con
parametri, schema d'uscita, semantica delle righe, ordine, errori,
complessità e un esempio. Le regole e i limiti dichiarati stanno nelle guide
di [`docs/`](docs/README.md); le schede li collegano senza ripeterli.

Le schede sono documenti scritti a mano; i loro esempi vengono eseguiti dai test.

## Orientarsi nel repository

| serve | sta in |
| --- | --- |
| le operazioni, una scheda ciascuna | [`docs/operazioni.md`](docs/operazioni.md) |
| il registro dei limiti dichiarati | [`docs/limiti.md`](docs/limiti.md) |
| `geo.make_valid`, `geo.polygonize`, `geo.split` senza GEOS | [`docs/topologia.md`](docs/topologia.md) |
| categorie d'errore ed effetto di un errore | [`docs/errori.md`](docs/errori.md) |
| piano, validazione, esecuzione, budget di memoria | [`docs/runner.md`](docs/runner.md) |
| metadati Arrow in ingresso e in uscita | [`docs/metadati-arrow.md`](docs/metadati-arrow.md) |
| formati, GeoParquet, confine di lettura | [`docs/file.md`](docs/file.md) |
| la CLI `plenora-data`, uscite, codici, deviazioni | [`docs/cli.md`](docs/cli.md) |
| l'SDK Python `plenora-data`: uso, errori, controlli, limiti, contratti | [`crates/plenora-data-py/README.md`](crates/plenora-data-py/README.md) |
| CRS integrati e riproiezione | [`docs/crs.md`](docs/crs.md), [`docs/riproiezione.md`](docs/riproiezione.md) |
| l'indice delle guide | [`docs/README.md`](docs/README.md) |
| regole non negoziabili del repository | [`AGENTS.md`](AGENTS.md) |
| perché una decisione è stata presa | `git log` |

## SDK Python

Python minimo 3.14: `.python-version` e' la fonte unica per SDK, CI e
rilascio, verificata da `scripts/check_python_version.py --runtime`.
La major 5.0.0 rimuove il supporto agli interpreti precedenti.

`crates/plenora-data-py` è l'SDK Python del componente (*Python SDK 1.0*):
distribuzione `plenora-data`, pacchetto `plenora_data`, le quattro
operazioni della CLI in forma sincrona e asincrona su tabelle PyArrow o
file, chiamando le stesse funzioni di `plenora_cli::api`. Uso, errori,
scadenza e annullamento, contratti adottati e limiti dichiarati sono nel
[README del crate](crates/plenora-data-py/README.md); la CI è
`.github/workflows/ci.yml`.

## Costruire e provare

Sono supportati esclusivamente Linux e Windows; il crate condiviso
`plenora-core` rifiuta gli altri sistemi con `compile_error!`.

Serve `rustup`: la toolchain (1.98.1) è fissata in `rust-toolchain.toml`.
Il workspace comprende il modulo nativo dell'SDK Python (PyO3), che si
collega a libpython: `cargo build` e `cargo test` vogliono un Python >= 3.14
nel `PATH` (o in `PYO3_PYTHON`).
L'unico codice nativo è libzstd, che `zstd-sys` compila con `cc` (niente
cmake): basta il compilatore C che il linker del target già richiede
(MSVC su Windows, `cc` su Linux).

```sh
cargo build --workspace --locked
cargo test --workspace --locked
```

### Suite lunga

Gli oracoli di massa (differenziali della validazione OGC, proptest con
migliaia di casi, soglie e configurazioni esplorate una per una) hanno due
misure. Senza variabili `cargo test` gira un sottoinsieme deterministico
degli stessi casi, scelto perché ogni ramo resti coperto; con
`PLENORA_TEST_LUNGHI=1` gira tutto:

```sh
PLENORA_TEST_LUNGHI=1 cargo test --workspace --locked
```

La suite lunga gira nel notturno settimanale e sul tag; le PR e i push eseguono la suite ordinaria senza filtri. La matrice completa ignorata per default gira nel notturno. `cargo test` locale resta senza filtri. Un valore diverso da `0` e `1` ferma i test che la leggono.

I gate completi prima di un commit sono in [`AGENTS.md`](AGENTS.md).

### Cosa fa girare le prove

```sh
python -m pip install -r requirements-ci-locale.txt -r requirements-sdk-build.txt -r requirements-sdk-tests.txt -r requirements-sdk-typing.txt -r requirements-verifica-contratti.txt
python scripts/qualifica.py --solo-verifica
python scripts/qualifica.py --rigenera
```

Servono la toolchain fissata, actionlint 1.7.12 e la cache Cargo al lock.
I contratti richiedono il checkout `target/contratti` al commit adottato.
Il runner esegue fmt, Clippy e anti-panic con e senza sonde, suite Rust
intera, guardie conservate, self-test Python, wheel native isolate, parita
delle superfici e tipi SDK. Non interrompe la raccolta al primo rosso.
Log e verbale sono in `target/qualifica/`; i comandi ambientali restano
espliciti come `da CI/VM`. `--rigenera` produce artefatti locali in target,
senza modificare prodotto, fixture, oracoli o policy.

### Fuzz

`fuzz/` è un crate cargo-fuzz con workspace e lock propri, così nightly e
libFuzzer restano fuori dalla toolchain fissata; le versioni comuni sono
quelle di `Cargo.lock`. La CI lo compila (`cargo check`, Linux e Windows), con `cargo fmt`; le campagne girano ogni settimana e sul tag. Ogni target ha in testa le invarianti che prova.
Oltre a «mai panico», gli errori si controllano su ogni asse: mai
`Internal` (salvo quello documentato di una dipendenza che va in panico in
una barriera durante quell'ingresso), mai un valore di cella nel testo o
nella diagnostica per riga (una sentinella nelle celle), e due esecuzioni
uguali in testo, categoria, fase e diagnostica. Poi ognuno ha un oracolo:

| target | superficie | oracolo |
| --- | --- | --- |
| `piano` | `Pipeline::from_json`, `validate` | round-trip del piano letto, validazione deterministica, rifiuti `InvalidPlan` |
| `esecuzione_tabellare` | ogni operazione tabellare del runner, dati generati | il runner contro la chiamata diretta del kernel (uuid solo nella forma), due esecuzioni uguali |
| `ordinamento`, `ordinamento_parallelo` | `table.sort` su dieci tipi, null, discendente; il secondo oltre 32 768 righe, nel ramo parallelo | un comparatore scritto nel target e l'ordinamento stabile di `std`; righe spostate intere; idempotenza |
| `esecuzione_geo` | `geo.from_wkt` e un'operazione geo, WKT arbitrario | due esecuzioni uguali; ogni cella geometria d'uscita si rilegge |
| `wkb` | decoder WKB dei kernel e camminata WKB dei file | ricodifica rileggibile e stabile; ciò che il decoder accetta il confine dei file lo accetta |
| `lettura_ipc`, `lettura_parquet` | confine di lettura dei file | due letture uguali; riscritta (IPC file e stream, Parquet) e riletta è la stessa, o per Parquet con geometrie la trasformazione GeoParquet documentata |
| `argomenti_cli` | grammatica della CLI | rifiuti `InvalidConfiguration`, lettura deterministica |
| `definizioni_crs` | PROJJSON, WKT1/WKT2 e risoluzione pubblica | corpus dei 169 integrati, rifiuti senza dati, limiti, determinismo e confronto con il CRS da identificatore |

`.github/workflows/notturno.yml` fa girare ogni target per 10 minuti ogni settimana e sul tag, con i corpus
iniziali di `scripts/genera_corpus_fuzz.py`; un crash fa fallire il job e i
reperti restano come artefatto. In locale le
campagne vogliono Linux (o WSL) con nightly e `cargo-fuzz`:

```sh
cargo +nightly fuzz build -O
cargo +nightly fuzz run esecuzione_tabellare -- -max_total_time=600
```

`lettura_parquet` gira con `-fork=1 -ignore_ooms=1 -malloc_limit_mb=1024
-rss_limit_mb=2048`: dentro `parquet` restano allocazioni dalle dimensioni
dichiarate nel file (limite «File costruiti apposta» in
[`docs/file.md`](docs/file.md#limiti-dichiarati)), e un caso di sola memoria
si conta e si salva senza fermare la campagna, che resta sui blocchi e sui
risultati sbagliati. Senza tetto, un caso così può far ripartire la VM di
WSL.

I panici attesi delle dipendenze dentro una barriera
(`plenora_core::panic_policy::barriera_di_dipendenza`) non fermano il fuzzer;
ogni altro panico sì, anche se una rete di sicurezza lo intercetta
(`fuzz/fuzz_targets/comune/aggancio.rs`). Corpus, crash e build restano
fuori da Git.

### Parita delle cinque superfici

Gli esempi delle schede enumerano ogni kernel e attraversano Rust, CLI,
runtime e SDK sincrono/asincrono sul wheel installato. Nessuna operazione
viene saltata: si confrontano risultati e rifiuti dichiarati. La CI SDK e
il rilascio eseguono gli stessi comandi su Linux e Windows (suffisso `.exe`
per i due eseguibili su Windows):

```sh
cargo run --locked -p plenora-io --example esporta_parita -- target/parita
cargo build --locked -p plenora-cli --bin plenora-data --example parita_superfici
target/debug/examples/parita_superfici target/parita target/debug/plenora-data
python scripts/verifica_parita_superfici.py target/parita
```

### Catena delle dipendenze

La politica comune approvata e il checker sono in
`.ci/plenora-dependencies/`; il checker resta quello dello snapshot comune.
Il comando unico di qualifica verifica
il digest dello snapshot e tutti i lock, inclusi fuzz e Parquet vendorizzato:

```sh
python .ci/plenora-dependencies/controlla_dipendenze.py --repo . --nome plenora-data-tools2
```

`--nome plenora-data-tools2` e' necessario anche nei worktree con un altro
nome di cartella: senza, il checker usa il nome della directory e rifiuta
un repository non censito con `input_schema_o_digest_non_valido`.

Le eccezioni sono solo quelle dello snapshot: nuovi archi o versioni dei
genitori richiedono revisione della politica comune, non una deroga locale.

La migrazione qualificata a heapless 0.9.4 tramite il fork di famiglia
`plenora-rstar` si riconcilia con `python .ci/aggiorna_dependency_policy.py`.
Lo script verifica le identita approvate nei lock, elimina solo eccezioni
orfane di questo repository e aggiorna manifesto, digest, snapshot e pin
del gate. Rifiuta nuove deviazioni; non viene eseguito automaticamente
in CI. Il fork si ritira quando rstar pubblica una versione con heapless
corretta.


`deny.toml` è la policy di cargo-deny: advisory rifiutate senza eccezioni,
licenze permissive in allowlist, solo crates.io o i crate di `vendor/`. Si
applica al grafo del workspace e a quello di `fuzz/`:

```sh
python scripts/check_cargo_deny.py   # in Docker, cargo-deny 0.20.2 fissato
cargo deny check && cargo deny --manifest-path fuzz/Cargo.toml check   # se installato
```

Il notturno la esegue ogni settimana e sul tag
(`.github/workflows/notturno.yml`): un'advisory nuova può farla
diventare rossa senza che il codice cambi.

### Copertura

`.github/workflows/notturno.yml`, settimanale e sul tag, misura tre superfici con
soglie separate in `scripts/coverage_budget.json`: il prodotto Rust
(`cargo-llvm-cov`, senza l'SDK), l'SDK Python (coverage.py, righe e rami) e il
suo binding nativo, misurato dal wheel instrumentato mentre gira la suite
Python. `scripts/check_coverage.py` fallisce chiuso su un report incompleto,
incoerente o che misura file fuori dai sorgenti dichiarati della superficie.
Le soglie sono la prima misura della CI (4 ottobre 2026) meno un margine di
circa un elemento sulle superfici piccole; si alzano a mano quando la
copertura sale, mai si abbassano per far passare una modifica. In locale:

```sh
cargo llvm-cov --workspace --exclude plenora-data-py --summary-only
```

### Rilascio

GitHub Releases è l'unica distribuzione. Le modifiche di ogni versione
stanno in [`CHANGELOG.md`](CHANGELOG.md), e il corpo della release le
riprende. Spingere il tag `v<versione del workspace>` avvia
`.github/workflows/release.yml`, che verifica che il CHANGELOG abbia la
voce datata della versione, costruisce e prova gli artefatti e li allega
alla release:

| artefatto | superficie |
| --- | --- |
| `plenora-data-linux-x86_64.zip`, `plenora-data-windows-x86_64.exe.zip` | CLI con avvisi di licenza |
| `plenora_data-<versione>-cp314-abi3-*.whl` (manylinux 2_34, Windows) | SDK Python |
| `plenora-data-tools-<versione>-source.tar.gz` | Rust (crate dal sorgente) |
| `plenora-data-tools-<versione>.sbom.cdx.json` | SBOM CycloneDX (`scripts/genera_sbom_rilascio.py`) |
| `plenora-data-tools-<versione>.adoption-manifest.json` | manifesto di adozione v4 |

Prima degli allegati: ogni wheel installato con la suite Python completa su
Python 3.14, Linux e Windows; la CLI Linux contro `plenora-contracts` al
commit adottato (`scripts/verifica_cli_contratti.py`); il manifesto generato
dagli artefatti veri e validato da schema e controlli dei contratti; lo SBOM
verificato contro i lock; poi le attestazioni di provenienza. La pubblicazione parte solo quando CI, notturno e verifiche degli artefatti sono verdi nel run del tag.

Gli avvisi di ogni crate Rust, i gate e le assenze locali che bloccano il
rilascio sono descritti in [docs/RELEASE.md](docs/RELEASE.md). CLI, wheel e
sorgente vengono confezionati e verificati da `scripts/licenze_artefatto.py`;
`python scripts/avvisi_crate.py` controlla offline i quattro grafi release.

Geometrie multiple: [primaria, selettori ed esempi eseguiti](docs/geometrie-multiple.md).

## CI locale derivata dai workflow

Il piano esecutivo si legge con `python scripts/ci_locale.py --piano`;
`python scripts/ci_locale.py --esegui --profilo pr` esegue i passi riproducibili
sull'host e scrive `target/ci-locale/<corsa>/ricevuta.json`, script e log.
Prima installare `python -m pip install -r requirements-ci-locale.txt` in un
ambiente Python della versione dichiarata in `.python-version`.
I self-test entrano nella discovery di `python scripts/esegui_guardie.py`.

Il runner deriva job, matrici, needs, condizioni, variabili, shell, directory,
servizi e comandi dai workflow, senza una seconda lista di gate. Tutti i job
restano nel JSON, compresi quelli fuori profilo. I filtri di evento sono
conservati: senza evento remoto PR rappresenta il sovrainsieme delle PR.
`--piano --profilo qualifica` distingue i workflow senza trigger PR;
`--piano --profilo release` distingue i workflow di rilascio. Qualifica e release
sono soltanto consultabili: l'esecuzione locale supportata e' PR e non pubblica.
La suite lunga resta quella dichiarata nel workflow, con il suo ambiente.

La mappa dichiarativa `ACTION_MAP` verifica checkout e setup Python/Rust gia'
installati, senza installare toolchain. Cache, upload e download di artefatti
Actions sono rappresentati ma non riprodotti. Le action ignote, i job di altra
piattaforma, i servizi/container non riprodotti, le dipendenze `needs` e le
espressioni non supportate producono **NON ESEGUITO**, con motivo.
Le composite locali e i workflow riusabili locali sono espansi nel piano.
`--job` seleziona un ID o una chiave; gli altri job restano NON ESEGUITO.
`--timeout` limita ogni processo; `--servizi-live` permette i comandi live ma
non crea i servizi dichiarati. `--offline` rifiuta i passi che richiedono rete.

I checkout aggiuntivi usano repository/ref/path del workflow, inclusi i pin
contratti e gli output runtime. Per una sorgente locale impostare
`CI_LOCALE_SORGENTE_PLENORA_CONTRACTS` (in generale il nome del repository
maiuscolo con trattini sostituiti da underscore); altrimenti la modalita'
online usa HTTPS. Il runner clona in una destinazione distinta, verifica lo
SHA risolto e quello ottenuto, rifiuta destinazioni modificate o estranee e
non resetta il worktree corrente. Il piano non prepara checkout ne' usa rete.

La ricevuta schema 2 conserva SHA iniziale/finale, stato dirty, hash delle
sorgenti, profilo, ambiente, servizi, toolchain richiesta, comando completo,
exit code, durata e log per passo. Un PASS richiede un processo terminato con
zero; un log che dichiara prove saltate resta NON ESEGUITO. Nessuna assenza
rende verde la corsa: exit code 1 se ci sono FAIL, 2 se incompleta, 0 soltanto
se tutti i job sono PASS. Anche cache e artefatti non riprodotti impediscono
lo zero aggregato. Gli override registrati sono `CARGO_BUILD_JOBS=4` e
`CARGO_INCREMENTAL=0`, oltre alle impostazioni di rete/pip. Le ricevute locali
non sostituiscono la CI Linux e Windows richiesta prima del merge.

### Contratti di famiglia

Prima di compilare le prove: `python scripts/contracts_checkout.py`.
Il comando prepara `target/contratti` dal repository pubblico al pin in
`crates/plenora-cli/adozione.json`, ne verifica impronta e pulizia e aggiorna
solo un checkout pulito; modifiche locali sono un errore. Qualifica e CI lo eseguono prima delle suite.
Schemi, cataloghi e vettori si leggono da quel checkout; non sono copie del prodotto.
