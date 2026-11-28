# CLI `plenora-data`

`crates/plenora-cli` è la superficie pubblica del componente
`plenora-data-tools` secondo il profilo data-tools di `plenora-contracts`,
versione 3, fissato al commit `38d68b402389855edbcecb7ce57c31e91282cb4e`: il binario
`plenora-data` (CLI 2.0) e le stesse quattro operazioni come funzioni Rust
(`plenora_cli::api`), più `data.run` 3, su Rust e runtime
([«`data.run` 3 sul runtime»](#datarun-3-sul-runtime)). Una sola tabella (`plenora_cli::operazioni::OPERAZIONI`)
dà comandi, aiuto, Capability Discovery 2.0 e la mappa degli export Rust; il
registro dei kernel di `data.catalog` deriva dal catalogo di `plenora-core`.

```sh
plenora-data --help [--format json]
plenora-data --version [--format json]
plenora-data capabilities [--format json]
plenora-data catalog [--format json]
plenora-data describe --input INPUT.arrow [CONTROLLI] [--format json]
plenora-data validate --plan PLAN.json [--input NAME=INPUT.arrow]... [CONTROLLI] [--format json]
plenora-data run --plan PLAN.json [--input NAME=INPUT.arrow]... --output [NAME=]OUTPUT.arrow...
                 [--overwrite] [CONTROLLI] [--format json]
# CONTROLLI: --deadline RFC3339 | --timeout-ms MS
```

| comando | operazione | contratto del risultato | controlli |
| --- | --- | --- | --- |
| `catalog` | `data.catalog` | `plenora-data-catalog-result-v2` | nessuno |
| `describe` | `data.describe` | `plenora-data-description-v1` | scadenza, annullamento |
| `validate` | `data.validate` | `plenora-data-plan-validation-result-v1` | scadenza, annullamento |
| `run` | `data.run` | `plenora-data-execution-result-v2` | scadenza, annullamento |

## Uscita e codici

Ogni invocazione scrive **un** documento JSON seguito da un a capo su
stdout, l'inviluppo `cli-envelope-v2` (`status`, `protocol_version` 2,
`component` `plenora-data-tools`, `component_version`, `contract`,
`command`, e `result` o `error`), e **niente su stderr**, tranne gli aborti
del processo che nessun hook intercetta (limite «Aborti senza inviluppo»
sotto): l'hook di panico è silenzioso (`plenora_core::panic_policy`, `Silent`) e un
panico diventa l'errore `internal` (exit 70) senza il testo del payload, con
effetto `unknown` per `run` (un output può essere già scritto). Senza
`--format` l'uscita è comunque JSON; solo `--help` senza `--format json`
stampa il testo d'aiuto (exit 0). Le chiavi escono in ordine: stesso
esito, stessi byte (provato su scoperta e `run`).

L'errore è la proiezione pubblica di `PlenoraError` ([«Errori»](errori.md#errori)),
mai un documento costruito a parte; il codice d'uscita è la proiezione
della categoria di CLI 2.0, sezione 8, con un `match` esaustivo:

| codice | categorie |
| --- | --- |
| 0 | successo |
| 2 | `invalid_plan`, `invalid_configuration` |
| 3 | `schema`, `data_mapping`, `crs`, `unsupported` |
| 4 | `resource_limit` |
| 5 | `io`, `not_found`, `conflict`, `concurrent_modification`, `protocol`, `authentication`, `authorization`, `timeout`, `transient` |
| 6 | `execution` |
| 70 | `internal` |
| 130 | `cancelled` |

Gli argomenti falliscono chiusi (`invalid_configuration`, exit 2): comando
o flag sconosciuto, flag di un altro comando, valore mancante (un valore
non comincia con `--`), flag ripetuto, argomento posizionale, `--format`
diverso da `json`, argomento non UTF-8 (tradurlo cambierebbe un percorso
in silenzio). I messaggi dicono la posizione, mai il testo ricevuto: un
argomento può essere un percorso. Gli alias deprecati del binding
(`inspect-dataset`, `transform`, …) non ci sono.

## Comandi

- **`catalog`**: `registry` è un documento `plenora-operation-registry-v1`
  con i kernel che un piano può eseguire (`{id, version, family}`);
  `kernels` un descrittore per ognuno dei 146 kernel del catalogo, con
  `status` (`available`, o `unavailable` con `reason`), `versions`
  (semantica, schema della config, analisi del contratto, kernel),
  `arity`, `result_shape`, `determinism`, `crs_requirement`,
  `required_backends` (sempre vuoto: niente GEOS né PROJ); `plan_format`
  `plenora-data-plan-v1`. `table.transpose` è `unavailable`
  (`plenora_pipeline::disponibilita`: il runner la rifiuta con ogni config,
  e `operazioni_doc.rs` prova l'elenco in entrambe le direzioni).
- **`describe`**: legge la tabella (Arrow IPC file o stream, o Parquet) con
  il budget di default (`DEFAULT_MAX_GOVERNED_MEMORY_BYTES`, 512 MiB), ne
  legge il contratto come lo leggerebbe un piano (stessa normalizzazione,
  stesse regole: metadati contraddittori sono un errore) e rende `rows`,
  `contract_version`, `active_geometry` e per colonna `name`, `type`
  (`descrivi_tipo`: senza metadati né fuso), `nullable`, `field_id` se
  c'è, e per una geometria il blocco canonico `plenora.geometry.*` senza
  `crs_definition`.
- **`validate`**: legge il piano (al più `max_plan_json_bytes`, UTF-8,
  `Pipeline::from_json`) e gli input, valida senza eseguire e rende
  `plan_format`, `plan_version`, `inputs`, `steps` (`out`, `op`) e per ogni
  output lo schema pubblicato (le colonne come in `describe`, con
  l'identità dei campi che `run` scriverà).
- **`run`**: `esegui_da_file_interrompibile`; i dati vanno nei file d'uscita
  (formato dall'estensione: `.arrow`/`.feather`/`.ipc` file, `.arrows`
  stream, `.parquet`), il documento dice per output `name`, `content_type`,
  `rows`, `columns` (mai il percorso) e per passo `out`, `op`, `rows_in`,
  `rows_out`, `division_by_zero_rows`. Una destinazione esistente è
  `conflict` senza `--overwrite`. `--output PATH` senza nome vale per un
  piano con un solo output; con più output ognuno si nomina
  (`--output NAME=PATH`, diviso al primo `=`).

## Scadenza e annullamento della CLI

`--deadline` (istante RFC 3339, come `plenora.execution.deadline` del
binding di runtime) e `--timeout-ms` (dall'avvio del comando), uno solo dei
due, diventano la scadenza dell'`Interruzione`; Ctrl-C e SIGTERM (crate
`ctrlc`, feature `termination`) alzano il segnale di annullamento. Si
controllano prima di leggere ogni input, prima di ogni passo, prima di
consegnare gli output, prima di scrivere ognuno e dopo l'ultimo: `timeout`
(exit 5, `EXECUTION_DEADLINE_EXCEEDED`) o `cancelled` (exit 130,
`EXECUTION_CANCELLED`), con la fase del punto di controllo. Dopo l'ultima
scrittura (fase `finalize`) gli output sono tutti alla destinazione e
l'effetto è `committed`, ritentativo `requires_recovery`: un annullamento
arrivato durante l'ultima scrittura non diventa un successo. Se il gestore
dei segnali non si installa, `describe`, `validate` e `run` non partono
(`internal`): dichiarano l'annullamento, e non girano senza.

## Capacità e attributi

`capabilities` descrive il binario che risponde: un'interfaccia (`cli`,
`plenora-cli-v2`, artefatto `plenora-data`) e le quattro operazioni che il
catalogo pubblico mette sulla CLI (non `data.run` 3, su Rust e runtime e
runtime) con i suoi contratti, tipi di contenuto e controlli. Gli
`attributes` seguono il contratto `plenora-data-capability-attributes-v1`
(di questo componente; CAP-013):

| campo | significato |
| --- | --- |
| `contract` | `plenora-data-capability-attributes-v1` |
| `kernel_registry` | `plenora-data-kernel-catalog-v2`: l'operazione usa il registro di `catalog` |
| `plan_contract` | `plenora-data-plan-v1`: il formato del piano di `validate` e `run` |
| `extension_content_types.input`, `.output` | tipi in più rispetto al catalogo pubblico: `application/vnd.apache.parquet` |
| `bounded_materialization` | `true`: le tabelle si materializzano intere, entro il budget (ARROW-011) |

La superficie Rust è `plenora_cli::api::{catalogo, descrivi, valida,
esegui}` con le forme che prendono anche tabelle in memoria
(`descrivi_tabella`, `valida_ingressi`, `esegui_ingressi`,
`esegui_in_memoria`: stesso corpo, quelle che l'SDK Python chiama); la mappa
operazione → export (`plenora_cli::capacita::mappa_rust`, contratto
`plenora-data-rust-surface-v1`) nasce dalla stessa tabella, e
`tests/superficie_rust.rs` la compila da consumatore. La mappa comprende
anche `data.run` 3 ([«`data.run` 3»](#datarun-3-sul-runtime)). Dalla stessa tabella
vengono le capacità dell'SDK Python e la sua mappa dei simboli
(`capacita::documento_della`, `capacita::mappa_python`; README di
`crates/plenora-data-py`).

Un crate che dipende da questi crate per percorso o git riceve gli stessi
`geo`, `wkt` e `parquet` vendorizzati del workspace: sono pacchetti con
nome proprio (`plenora-geo`, `plenora-wkt`, `plenora-parquet`), non
`[patch.crates-io]`, che Cargo applica solo al workspace radice. Non serve
copiare nessuna `[patch]` nel consumatore; `tests/consumatore_esterno.rs`
risolve un consumatore fuori dal workspace e ne controlla il grafo. Nel
grafo resta anche il `wkt` di crates.io, dipendenza di `geozero` per un
lettore WKT (e il lettore CSV che lo chiama) che nessun crate usa
(`clippy.toml` e la prova li vietano). Il profilo di
compilazione invece è quello del consumatore: serve `overflow-checks =
true` anche nel suo `[profile.release]`
([«Profilo di compilazione di chi usa i crate come dipendenza»](limiti.md#profilo-di-compilazione-di-chi-usa-i-crate-come-dipendenza)).

## `data.run` 3 sul runtime

`plenora_cli::api::esegui_artefatti` è `data.run` versione 3 (profilo
data-tools v3, DT-RUN-001..DT-RUN-008, decisione 0008 di
`plenora-contracts`): la rappresentazione runtime di un piano con output
nominati. Prende il testo della richiesta
`plenora-data-execution-input-v3` (il piano e, per ogni input e output, un
riferimento opaco ad artefatto) e un `RisolutoreArtefatti` dell'applicazione,
che legge le sorgenti, prepara e pubblica le destinazioni (RT-015);
restituisce il manifesto `plenora-data-execution-result-v3`. Non ha comando
CLI né simbolo Python, e i documenti `capabilities` della CLI e dell'SDK non
la elencano. Il binding reale `plenora_cli::runtime_binding::RuntimeBinding`
la espone come `plenora.data-tools#data.run@3`; trasporto, autorizzazione e
risoluzione dei riferimenti restano all'applicazione.

Il percorso, in ordine: richiesta chiusa (chiavi ripetute, campi sconosciuti,
riferimenti con la forma di un percorso e tipi fuori elenco sono
`invalid_configuration`; il piano si legge dal suo testo con le regole di un
file di piano); nomi uguali a quelli del piano e destinazioni distinte;
`prepara` del risolutore; ogni sorgente in un file temporaneo privato con
byte, SHA-256 e firma del formato dichiarato verificati; il piano con la
semantica di `data.run` 2, uscite in file temporanei; poi la pubblicazione,
una destinazione alla volta nell'ordine del piano. Fino alla pubblicazione
un errore non ha effetti (`remote_effect: none`); un fallimento della
pubblicazione porta l'effetto che il risolutore sa provare
(`PubblicazioneFallita`: `none` solo se nulla è stato scritto e nulla prima,
`partial`, `unknown`); un'interruzione dopo la prima pubblicazione è
`partial`, e una arrivata durante l'ultima è `committed`, mai un successo.
Degli errori del risolutore passa solo il tipo (`RifiutoDestinazioni`, il
`ErrorKind` delle letture e delle pubblicazioni), mai il testo, che può dire
ciò a cui un riferimento si è risolto (DT-RUN-008). Un campo facoltativo
scritto `null` è una richiesta malformata, come nel piano. `tests/run_artefatti.rs` lo prova con un risolutore strumentato
che registra l'ordine di letture e pubblicazioni e inietta i guasti; le
tabelle pubblicate sono quelle di `esegui_in_memoria` sullo stesso piano.

## Verifica e adozione

- `cargo test -p plenora-cli`: il binario come sottoprocesso (stdout,
  stderr, codice, documento intero) contro gli schemi dei contratti copiati
  in `crates/plenora-cli/tests/fixtures/contratti/` con il loro SHA-256
  (`provenienza.json`): inviluppo, errore, capacità (più CAP-005 e
  CAP-007), registro dei kernel contro `data-kernels-v2` (DT-001),
  operazioni, contratti, effetti e attributi contro `data-tools-v3`, comandi
  contro `bindings/cli-v1.json`, diagnostica per
  riga, canarini (dati e percorsi) mai nell'uscita;
- `python scripts/verifica_cli_contratti.py --binario <plenora-data>
  --contratti <checkout di plenora-contracts>`: le stesse verifiche di
  scoperta e d'errore con `jsonschema` e `tools/conformance_checks.py` dei
  contratti (il venv dei contratti ha i pacchetti);
- `python scripts/verifica_adozione.py --contratti <checkout>`: pin coordinati,
  copie contro i blob Git e SHA-256, catalogo v3, stati dei requisiti e
  forma del manifesto; poi esegue dal checkout fissato `tools/validate_specs.py`,
  `tools/test_messages.py`, `tools/test_gate_fuzz.py` e
  `tools/test_message_sentinels.py` (mutazioni sentinella e confronto della
  cache con l'oracolo senza cache). Il checkout deve essere **pulito** alla
  revisione fissata: i digest leggono i blob Git, le prove eseguono il
  worktree, e un file modificato o aggiunto farebbe eseguire prove diverse
  da quelle adottate. Ogni fallimento ferma il gate con
  diagnostica fissa, senza riportare l'output delle prove esterne.
  Nessun artefatto di rilascio viene pubblicato.
  Il profilo copiato ha suffisso `.md.txt` per conservarlo come fixture,
  con i link relativi del repository originale; il gate dei contratti
  verifica quei link nella copia originale.
  La CI esegue lo stesso gate locale prima della verifica della CLI,
  inclusi cataloghi, assenze intenzionali, vettori e prove del gate esterno.
- `python scripts/genera_manifesto_adozione.py`: il manifesto v4 dagli
  artefatti costruiti (versione e digest), con la sorgente
  `crates/plenora-cli/adozione.json` (pin, profilo, contratti). Non c'è
  un manifesto nel repository: senza un artefatto rilasciato il digest
  sarebbe di una build qualsiasi.

## Contratti adottati

Il profilo adottato e' data-tools versione 3 (`plenora-data-tools-profile-v3`,
decisione 0015), con `catalogs/data-tools-v3.json` e Public Catalogs 2.0.
Il pin e' `38d68b402389855edbcecb7ce57c31e91282cb4e`; la sorgente del
manifesto (`crates/plenora-cli/adozione.json`) registra requisiti, stati e
motivazioni. Identita delle operazioni e registro `data-kernels-v2` invariati.

CAT-001 e CAT-002 distinguono il catalogo obiettivo dalla disponibilita:
ciascuna discovery annuncia soltanto la superficie che risponde. La discovery
`runtime_capabilities()` risponde all'entrypoint
`plenora.data-tools#capabilities@1`: contratto `plenora-runtime-binding-v2`,
versione 2, wire 1. Espone `data.catalog@2`, `data.describe@1`,
`data.validate@2` e `data.run@3`, dalla stessa tabella di routing.

CAT-003 e DT-ABS-001 vietano `data.run@3` su CLI e Python; li' resta `@2`.
DT-ABS-002 vieta `@2` sul runtime. I cinque percorsi usano gli stessi algoritmi:
le versioni distinguono la rappresentazione locale da quella ad artefatti.

Il binding verifica grammatica, selettori e controlli prima di chiamare il
resolver. Le reiezioni hanno fase `validate`, effetto `none`, retry `never`;
quelle d'esecuzione conservano gli assi della causa. Nessun risultato viene
troncato: il limite di 8 MiB comprende payload e metadati JSON compatti; un
superamento dopo pubblicazione e' `resource_limit/finalize/committed/never`.
L'host gestisce negoziazione/downgrade e registro del contesto per identita
(RT-026/027), esterni all'inviluppo, prima di chiamare il binding; questa
libreria non e' un broker o un'implementazione del trasporto.

Forme component-owned del payload: catalog riceve `{}`; describe riceve byte
Arrow file/stream o Parquet; validate riceve JSON con `plan` e `inputs`
(mappa dei riferimenti, stessa forma delle sorgenti run@3), oppure una tabella
binaria con il piano JSON nel metadato `plenora.data.plan` e un solo input.
run@3 riceve il documento chiuso del pin. Il suo payload risultato resta
chiuso e invariato; il metadato opzionale `plenora.data.localized_effects`
contiene JSON con `contract: plenora-data-localized-effects-v1` e gli effetti
per passo (`out`, `op`, `effects`), dalla stessa politica di CLI/SDK.

La parita del catalogo completo si esegue con `esporta_parita` (esempio IO),
`parita_superfici` (esempio CLI) e `scripts/verifica_parita_superfici.py` sul
wheel installato, anche nella CI SDK Linux/Windows. I casi sono le schede:
nessuna operazione esclusa; pivot senza mapping e transpose verificano il
medesimo rifiuto, UUID casuali schema/cardinalita e validita degli UUID.

ERR-016 e' implementato: l'esito ignoto di una pubblicazione non cambia la
categoria della causa (`io` o `timeout`), con `never` per I/O non transitorio e `requires_recovery` per timeout
(DT-RUN-006, ERR-006); la fase
rimane `write`, non il commit di una transazione di database. La prova e'
`pubblicazione_ignota_conserva_la_categoria_della_causa`.

Arrow Geometry Semantics 1.0 (`plenora-arrow-geometry-semantics-v1`) e adottato
con il [censimento delle 25 regole e le deviazioni](geometry-semantics.md).
Il runner dei vettori al pin prova API e CLI; le deviazioni non valgono come
conformita. Interoperability Vectors 1.0 (INTEROP-001..005) resta non rivendicato:
non si attesta l'esecuzione delle catene intercomponente. L'adapter REST-to-Arrow
(RA-001..010) e dell'applicazione e non e fornito dal kernel.
Le decisioni 0019 e 0020 aggiungono esempi e verifiche di commit database,
non un'operazione di database al componente. La revisione non contiene una
decisione 0016. I messaggi senza dati e la cache del fuzz (#39, #40,
decisione 0021) sono adottati eseguendo il gate dei contratti al pin:
non modificano le campagne Rust di questo repository.

- **Piano**: `plenora-data-plan-v1` (Data Plan 1.0, [«Il piano»](runner.md#il-piano)),
  senza hash di piano; un piano dei formati 4, 5 o 6 si rifiuta con
  `invalid_plan` (DPLAN-013).
- **Kernel**: la versione è quella della semantica osservabile, uguale al
  registro comune `data-kernels-v2`; `table.transpose` è `unavailable` con
  il motivo e fuori dal `registry` del risultato (DT-001).
- **`data.run`**: la versione 2 ha `side_effect: local`, output nominati
  (`--output NAME=OUTPUT.arrow`, o `--output OUTPUT.arrow` per un piano con
  un solo output) e non è legata al runtime; la versione 3
  (`side_effect: remote`, superfici Rust e runtime) ne è la rappresentazione
  runtime ([«`data.run` 3»](#datarun-3-sul-runtime)).
- **Parquet**: estensione dichiarata negli attributi
  (`extension_content_types`), fuori da `content_types`.
- **Materializzazione**: `describe`, `validate` e `run` dichiarano
  `bounded_materialization` (ARROW-011 lo ammette): le tabelle stanno nel
  budget del piano ([«Budget di memoria»](runner.md#budget-di-memoria)).
- **Budget**: `max_governed_memory_bytes` (default pubblicato
  `DEFAULT_MAX_GOVERNED_MEMORY_BYTES`, 536 870 912 byte) e i limiti del
  runner (DPLAN-009..DPLAN-011); il profilo isolato non esiste.
- **SDK Python**: superficie condizionale, binding `plenora-data` /
  `plenora_data` ([README del crate](../crates/plenora-data-py/README.md)).
- **Metadati Arrow**: le regole DT-ARROW-001..DT-ARROW-004 del profilo sono
  quelle di [«Metadati Arrow»](metadati-arrow.md#metadati-arrow).
- **Effetto delle superfici** (SB-001, decisione 0009): nessuna superficie
  aggiunge un effetto oltre il `side_effect` dell'operazione (`run` scrive
  solo dove il chiamante dice, ed è già `local`), quindi le capacità non
  hanno `plenora.surface_side_effects` né altre chiavi `plenora.`
  (CAP-013).
- **Sonde runtime** (`vectors/runtime-probes-v1`, RT-016..RT-023,
  decisione 0010): eseguite da `tests/run_artefatti.rs` sul binding reale,
  insieme a identita, rifiuti senza resolver, pubblicazioni parziali e ignote.
- **Pulizia dopo la pubblicazione** (ERR-015): la rimozione fallita della
  cartella temporanea di `data.run` 3 è un errore in fase `cleanup`,
  `committed`, ritentativo `never`.

## Limiti dichiarati della CLI

- **`data.run` 3: interruzione fra le fasi, non durante il risolutore.**
  *Regola*: scadenza e annullamento si controllano prima di leggere ogni
  sorgente, nel runner e prima di ogni pubblicazione.
  *Ambito*: `api::esegui_artefatti`.
  *Hazard*: una lettura o una pubblicazione lenta del risolutore non si
  interrompe dall'interno; un'interruzione che arriva durante una
  pubblicazione ha effetto alla successiva.
  *Rientro*: un risolutore che riceva l'`Interruzione`.
- **`data.run` 3: le sorgenti passano dal disco.**
  *Regola*: ogni sorgente e ogni uscita si scrivono in una cartella
  temporanea privata, tolta alla fine, per riusare il confine di lettura e
  la scrittura atomica di `plenora-io`.
  *Ambito*: `api::esegui_artefatti`.
  *Hazard*: serve spazio su disco pari a sorgenti più uscite. Dopo un
  successo la cartella si toglie e la rimozione si verifica (un fallimento
  è un errore in fase `cleanup`, `committed`, ritentativo `never`:
  ERR-015); dopo un errore la toglie il distruttore, senza
  verifica, e un processo terminato a forza la lascia.
  *Rientro*: una lettura del confine da un flusso in memoria.
- **`data.run` 3: interi scritti con frazione o esponente.**
  *Regola*: `schema_version` e `expected.size` si leggono come interi JSON
  scritti come interi.
  *Ambito*: `api::esegui_artefatti`.
  *Hazard*: `1.0` o `1e0`, che JSON Schema conta come interi, sono
  `invalid_configuration`: un rifiuto, mai una conversione.
  *Rientro*: una lettura decimale esatta delle forme integrali.

- **`validate` legge le tabelle intere.**
  *Regola*: la validazione guarda solo gli schemi.
  *Ambito*: `validate`, `plenora_io::valida_da_file`.
  *Hazard*: per avere lo schema si leggono gli input interi, entro il
  budget del piano: costa tempo e memoria quanto la lettura di `run`, e un
  input oltre il budget fallisce anche in validazione.
  *Rientro*: una lettura del solo schema (footer IPC, metadati Parquet)
  con le verifiche del confine di lettura.
- **Annullamento dal sistema operativo non provato da un test.**
  *Regola*: Ctrl-C e SIGTERM diventano `cancelled`, exit 130.
  *Ambito*: `main.rs` e il gestore di `ctrlc`.
  *Hazard*: i test alzano il segnale direttamente (lo stesso
  `Arc<AtomicBool>` del gestore); che il sistema operativo consegni Ctrl-C
  al gestore lo garantisce `ctrlc`, non un test di questo repository
  (mandare Ctrl-C a un sottoprocesso vorrebbe FFI). Un secondo Ctrl-C non
  interrompe di più: il processo finisce al controllo successivo.
  *Rientro*: un test d'integrazione Unix che manda SIGTERM al sottoprocesso.
- **Interruzione cooperativa.** Scadenza e annullamento si controllano
  fra letture e scritture e anche nelle scansioni strumentate dei kernel
  ([«Limiti dichiarati del runner»](runner.md#limiti-dichiarati-del-runner)).
  La lettura di un file e le chiamate atomiche alle dipendenze possono
  terminare oltre la scadenza: non esiste un limite temporale di arresto.
- **Stdout non scrivibile.**
  *Regola*: CLI 2.0, sezione 4: un documento JSON completo su stdout.
  *Ambito*: ogni comando (`plenora_cli::consegna`).
  *Hazard*: con una pipe chiusa o un disco pieno il documento manca o è
  troncato; il processo esce con 5 (la categoria `io`), mai 0, non scrive un
  secondo documento e niente su stderr. Il codice non dice più l'esito del
  comando: un `run` può aver scritto i suoi output, quindi chi riceve 5
  senza un documento completo tratta l'esito come ignoto.
  *Rientro*: nessuno dentro il processo (stdout è il solo canale del
  contratto); un chiamante che legge stdout fino in fondo non lo vede.
- **Panici fuori dal thread principale.**
  *Regola*: un panico diventa `internal` (CLI 2.0, sezione 6).
  *Ambito*: i thread che la CLI non intercetta con `catch_unwind`: il
  thread del gestore di Ctrl-C (`ctrlc` vi chiama `expect`).
  *Hazard*: l'hook di `main.rs` conta, senza payload, ogni panico fuori
  dalle barriere di dipendenza in qualunque thread
  (`panic_policy::panici_fuori_dalle_barriere`); la base si prende subito
  dopo l'installazione dell'hook e prima di avviare il gestore
  (`esegui_invocazione_dal`). Un panico contato prima del controllo finale
  dell'invocazione (l'ultima lettura del conto in `proteggi`) trasforma un
  successo in `internal` (exit 70, effetto `unknown` per `run`); un panico
  in corsa con quel controllo, o successivo (fino alla scrittura su
  stdout), non si osserva, e l'invocazione resta `ok`: altre letture
  sposterebbero solo la finestra, e il conto non è una sincronizzazione
  con il thread che va in panico. È accettabile perché a quel punto il
  lavoro è concluso e il suo esito è vero: si perde solo la possibilità di
  annullarlo in quella finestra. Il controllo è alla fine, non ai punti di
  controllo dell'annullamento: se il thread del gestore muore prima, il
  comando prosegue senza annullamento fino in fondo, e solo allora
  fallisce. Il conto è del processo: chi usa la libreria con più
  invocazioni concorrenti nello stesso processo vede il panico di una,
  contato prima del controllo finale di un'altra, far fallire anche
  quella con un `internal` falso al posto di un successo vero. Il test
  della CLI (`tests/panico_di_un_altro_thread.rs`) prova la base passata a
  `esegui_invocazione_dal`; che `main.rs` la prenda prima di avviare il
  gestore, e il passaggio da `esegui_invocazione_os`, non sono provati da
  un test (`main.rs` resta minimo e senza test per scelta).
  *Rientro*: un gestore dell'annullamento per invocazione, sorvegliato e
  riunito (`join`) prima del controllo finale, così che un suo panico sia
  sempre visto; il conto letto anche ai punti di controllo
  dell'`Interruzione`; un conto per invocazione, se servirà la concorrenza
  in un processo.
- **Aborti senza inviluppo.**
  *Regola*: CLI 2.0, sezione 4: un documento su stdout e niente su stderr
  in ogni caso.
  *Ambito*: ogni comando.
  *Hazard*: un'allocazione impossibile (la libreria standard scrive
  «memory allocation of N bytes failed» su stderr e abortisce), uno stack
  esaurito e un panico dentro un `Drop` durante un altro panico terminano
  il processo senza inviluppo e senza passare dall'hook; il codice d'uscita
  è quello dell'aborto del sistema operativo, non uno della tabella sopra.
  Con file costruiti apposta l'allocazione impossibile è raggiungibile
  (limite «File costruiti apposta: aborto del processo» di
  [«File»](file.md#file)). Garanzia indebolita: un chiamante che non trova un
  documento su stdout deve trattare l'esito come ignoto.
  *Rientro*: la CLI in un processo figlio sorvegliato da un processo padre
  che trasforma l'aborto in un errore `internal` con effetto `unknown`.
- **Attributi senza schema JSON.** Il contratto
  `plenora-data-capability-attributes-v1` e i documenti dei risultati
  (`plenora-data-*-v1`) sono descritti qui, non da uno schema JSON
  pubblicato; i test ne verificano la forma campo per campo.

Geometrie multiple: [primaria, selettori ed esempi eseguiti](geometrie-multiple.md).

## Delta dei contratti al pin 38d68b4

Il censimento completo dei 135 file cambiati fra `3aec9f7` e `38d68b4`
è in `contract_delta` di [`adozione.json`](../crates/plenora-cli/adozione.json).
Ogni percorso rinvia a una classificazione con ambito e prova; il gate
`verifica_adozione.py` confronta l'insieme con Git, senza esclusioni implicite.

| Modifica | Stato per data e prova |
| --- | --- |
| Decisione 0022, fixture field-id e vettori arrow-v1 mixed | Adottata: ID ricevuti conservati, mancanti assegnati al confine pubblico, metadati uguali fra API e CLI; `mixed` senza lista omette la chiave, `types=""` è un errore `schema`. Prove in `geometry_semantics.rs`; SDK sullo stesso percorso API. La lettura da database resta fuori dal profilo data. |
| Decisione 0023, specifica primaria, vettori arrow-primary, geoparquet-primary, primary-composition e interop-primary | Adottata per il ruolo data: PRIM-001..009, identità e provenienza, selettori e GeoParquet. Prove di composizione primaria e matrice metadati; non si rivendica l'esecuzione di altri componenti. |
| Oracolo CRS con maiuscole solo ASCII | Adottata nel sottoinsieme supportato dal risolutore, che usa confronti ASCII. Restano le deviazioni GEO già dichiarate in [Geometry Semantics](geometry-semantics.md). |
| Profilo IO v3, IO-PY-001, IO-ARROW-001 e binding IO | Non applicabili al profilo data-tools v3. Data mantiene DT-ARROW-001..004 e le relative deviazioni; IO-ARROW-001 non sostituisce le sue regole di completamento. |
| File Interchange, catene io/storage | Non applicabili: data non espone queste operazioni né storage. |
| Harness intercomponente, vettori interop-v1 e interop-assignment field-id | Catene non applicabili al componente isolato; la regola locale della decisione 0022 è adottata e provata separatamente. |
| Validatore e gate dei contratti | Adottati come strumenti esterni da `verifica_adozione.py` e `verifica_cli_contratti.py`. |
| CI, dipendenze, guardie e documentazione informativa dei contratti | Non applicabili come requisiti data; le specifiche normative collegate sono censite separatamente. |

Non si introducono nuove deviazioni: ambito, hazard e rientro delle deviazioni
GEO e DT-ARROW restano nel manifesto e nelle guide collegate.


La pulizia della compatibilita verifica tutti i manifesti JSON tracciati:
`contracts_source.revision` deve coincidere con il pin di adozione, anche
quando viene aggiunto un secondo manifesto. `contract_delta.from` resta
il riferimento di confronto, non una seconda adozione. Al checkout
`0afbcf0035cd1528769c7772842374be82e65f90` il manifesto era gia allineato;
i riferimenti descrittivi CLI/SDK sono ora coerenti. La rimozione del
lookup degli id storici non cambia il catalogo canonico del pin e non
introduce deviazioni di contratto. Le deviazioni gia dichiarate restano
esplicite nel registro.

## Precisione delle scadenze

Le deadline RFC3339 usano secondi firmati e nanosecondi, confrontati con il
clock civile in `i128` nel modulo `plenora_core::tempo`. Una scadenza
passata scade al primo controllo anche prima dell'epoca nativa Windows;
non si converte chrono in `SystemTime`. Una frazione oltre nove cifre con
cifre ulteriori non nulle e un secondo intercalare si rifiutano. Se la
somma sul clock monotono perde precisione o supera il suo dominio, la CLI
restituisce `InvalidConfiguration`, il binding runtime `Protocol` in fase
`validate`. Il runtime rifiuta le scadenze passate con `Timeout`.
La grammatica RFC3339 mantiene gli anni a quattro cifre; gli offset sono
applicati senza restringere l'istante UTC risultante a quel calendario.
