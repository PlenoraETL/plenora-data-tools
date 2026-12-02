# Changelog

Le modifiche di plenora-data-tools per versione. Le versioni seguono il
versionamento semantico in senso stretto: un piano, una config o un uso
dell'API valido in una versione e rifiutato o interpretato in modo diverso
nella successiva è un cambiamento incompatibile e fa salire la major.

Il corpo di ogni release GitHub riprende la voce della sua versione. Una
voce è «non rilasciata» finché il tag non esiste; prima di pubblicare la
release si sostituisce con la data, e `release.yml` rifiuta una release
la cui versione non ha qui una voce datata.

## [8.0.1] - non rilasciata

### Pulizia

- Censimento dei doppioni e pulizia, senza cambi di comportamento: gli aiutanti
  di prodotto hanno una sola casa (`geometry_type_name`, `point_cmp` del noder,
  `radians` dei certificati); le fixture dei bench stanno in `examples/comune`;
  gli aiutanti di prova in `test_support`.
- Oracoli differenziali: le metriche di `fuzzy_join` e l'uguaglianza del
  percorso 6.1 sono riscritte in forma indipendente dal kernel (prima erano
  copie letterali, e il confronto non le provava); gli oracoli dei digest, di
  `extended_algorithms`, dei predicati e della decomposizione esaustiva
  importano dal prodotto la sola validazione dell'input, dichiarandolo.
- Tolti cinque test dell'oracolo `arrangement` che ripetevano quelli del
  prodotto con gli stessi input; i due test delle categorie DE-9IM sono uno.
  `docs/PROMESSE.md` aggiornato.
- Nuovo gate `scripts/code_size.py`: tetto delle righe di prodotto alla misura
  esatta, in `assurance/registries/code-size-budget.json`.

## [8.0.0] - 2026-12-02

### Incompatibile

- **Verifica unica dei passi geo e precedenza degli errori.** Prima del
  kernel ogni colonna geometria operando si verifica prima nel contratto del campo
  su tutte le celle (buona forma, SRID, tipi, dimensioni: l'ordine dei vettori
  di famiglia) e poi in una sola passata di decodifica in ordine di riga, per
  cella: struttura WKB, tipi dichiarati, dominio del CRS, validità OGC (tranne
  `make_valid` e `geometry_diagnostics`). La precedenza dichiarata è: errori di piano e
  config, poi schema/tipi/CRS/limiti sullo stato preparato, poi i rifiuti
  delle celle di tutte le righe, poi il calcolo con i suoi errori per riga.
  Codici e testi degli errori sono quelli di prima; cambia **quale esce per
  primo** quando un ingresso ha più difetti: una geometria non valida alla
  riga 0 precede ora un errore di tipo dichiarato alla riga N e un errore di
  parametro del calcolo (per esempio la tolleranza di `simplify` non
  rappresentabile per la geometria di una riga). I parametri di `snap`,
  `subdivide`, `cluster_dbscan`, `dissolve` e la lama di `split` si verificano
  in validazione, prima dei dati, come gli altri; le griglie NTv2 di
  `reproject` si leggono in validazione, non a ogni esecuzione. Vale da CLI,
  SDK Python e Rust (`PipelineValidata`). Nessun cambiamento per i piani
  senza difetti nei dati.

### Manutenzione

- I kernel geometrici espongono le varianti `*_validated`, `*_geometrie` e
  `*_celle` su dati già verificati; il runner le usa e non ripete i controlli
  comuni (buffer Arrow, schema, config, validità OGC), che prima si
  ripetevano fino a tre volte per passo. I buffer Arrow di ogni tabella si
  validano una volta, all'ingresso fra le residenti. Le facciate pubbliche
  che verificano da sole restano per i chiamanti esterni.
- Kernel tabellari: gli helper comuni (`replace_or_append`, `batch_with_rows`,
  `select_rows`, `validate_sortable`, `visit_key_ids`, `prendi_righe`,
  `setops::validate_schema`) non rivalidano i buffer a ogni chiamata (prima
  anche in ciclo, con costo quadratico); le guardie di schema e config stanno
  nelle facciate pubbliche, i corpi `*_verificato` partono dal lavoro. La
  formula nel percorso generico risolve le colonne una volta per passo.
- Un solo canale degli effetti dal kernel al resoconto (divisioni per zero e
  parti scartate di `make_valid`); un solo ciclo di riparazione e filtro per
  `make_valid` (facciata e runner). Rimosse due facciate senza chiamanti:
  `dissolve::gruppi_in_ordine` e `valori_arrow::verifica_tabella` (resta
  `verifica_colonne`).

## [7.1.0] - 2026-11-30

- Contratti di famiglia letti dal checkout verificato del pin; eliminate le copie
  versionate e i confronti copia/pin, compresi i registri di provenienza derivati.
- Matrice fissa di equivalenza CLI, SDK Python e Rust per sei famiglie e tre
  errori, con confronto degli esiti e dei dati Arrow tra Linux e Windows in CI.
- Rimossi i rifiuti dello zero per quattro campi di Limits non applicati dal
  prodotto; default di righe, byte WKB e profondita condivisi da una fonte.
  Restano le guardie effettive su memoria e geometrie.

## [7.0.0] - 2026-11-30

### Manutenzione

- Oracoli Parquet: ammesse le due impronte esatte Windows/Unix dei file
  gzip nulli PyArrow 25 (solo byte OS degli header gzip). Il testo degli
  esiti e la categoria `Unsupported` restano invariati.

- P10: lettori IPC da byte e reader e lettore Parquet generico condividono
  limiti e decodifica con le facciate da file. Preflight della pubblicazione
  e precedenza dei controlli runtime conservati.

- P9: lexer condiviso dalle guardie Rust e dei commenti, con i rispettivi
  dialetti conservati; riuso del codice analizzato e delle letture nel
  controllo dei documenti, con cache limitata alla singola scansione.


- P8: dissolve consuma le geometrie della partizione senza cloni profondi
  e riusa i riferimenti dei campi nel batch ausiliario. Benchmark esteso
  al percorso Arrow con chiave e aggregato.


- P7: sjoin riusa configurazione tipizzata e indici destri dell'analisi.
  Make_valid conserva la precedenza globale delle riparazioni sui filtri.


- P6: raccolta e consumo controllato condividono lo stesso iteratore;
  checkpoint, preallocazione e messaggi degli errori restano invariati.


- P5: helper Arrow condivisi per accesso tipizzato e sostituzione di colonne,
  con schema preparato, metadati e controlli di montaggio conservati.


- P4: facciate tabellari autonome e corpi interni che riusano la verifica
  Arrow del dispatch; ordinamento senza seconda scansione delle colonne.


- P3, percorso geo: selezione degli operandi e configurazione senza selettori
  conservate dall'analisi e riusate per preparazione ed effetti del runner.

- P3, preparazione tabellare: configurazione tipizzata condivisa fra runner
  e analisi del contratto, senza seconda deserializzazione o clone del JSON.
  La facciata pubblica conserva l'ordine delle verifiche sugli ingressi.
  Questa parte non comprende ancora il riuso degli indici e il percorso geo.

- Processo di famiglia: comando unico di qualifica locale/CI con verbali,
  rimozione dei registri derivati e relativi confronti, mantenimento degli
  oracoli indipendenti e prove della riga che fa rosso. CI Ubuntu/Windows,
  notturno settimanale e rilascio dal tag con pubblicazione subordinata a
  CI, notturno e artefatti verificati nello stesso run.

- Unica proiezione JSON dei passi per memoria, artefatti ed effetti runtime.
  Campi, omissione delle perdite assenti e separazione degli effetti nel
  manifesto chiuso restano invariati; nessun campo di budget Rust è esposto.

- Profili dev e test con simboli ridotti e separati; qualifica senza
  incremental per contenere PDB e copie delle build Windows.
- Documentazione allineata ai checkpoint cooperativi: i campi dichiarativi
  del catalogo non decidono l'annullabilità corrente né la fusione dei passi.
- Cronaca rimossa dai commenti, conservando contratti, oracoli e limiti.
  Motivazioni pregresse ora registrate: il budget conta ogni allocazione
  Arrow una sola volta, mentre le stime di copia contano le viste; confondere
  le due misure sovrastima i batch IPC. I gruppi geo usano il confronto
  naturale tipizzato, perché le chiavi testuali con lunghezza prefissa
  alterano l'ordine. I tipi run-end e union restano esclusi finché non sono
  qualificati su tutti i kernel, anche dopo le correzioni upstream.
- Le correzioni numeriche pregresse preservano ID e contatori fino all'ultimo
  valore rappresentabile, lettura esatta dei limiti JSON oltre 2^53,
  distanze asof senza arrotondamento e conversioni temporali dal valore
  nativo. Gli offset dipendono dall'istante della cella; i segni numerici
  ripetuti sono rifiutati. Queste motivazioni restano coperte dai test invariati.
- Nel backend Rust, segni e ordini d'area esatti evitano la cancellazione
  delle somme di Gauss. LINEWORK dipende dall'insieme dei lati nodati;
  ricucitura delle catene e conservazione dei lati comuni impediscono buchi
  persi. I controlli di split sono riferiti alla precisione geografica,
  perché tolleranze relative fisse rifiutavano geometrie traslate valide.
  Il ripristino dell'overlay aggancia solo vertici e lati assiali vicini:
  agganci per singola ascissa a componenti lontane spostavano anche incroci
  esatti. I predicati di contatto lavorano sulle coordinate originali e le
  componenti collassate restano linee o punti; la copertura si somma per
  anello per impedire che tolleranze per pezzo nascondano un buco intero.
  L'aritmetica separata di Dekker conserva i propri arrotondamenti: le
  sostituzioni con FMA o midpoint non sono trasformazioni meccaniche.
  I confronti GEOS del laboratorio d'origine non qualificano automaticamente
  il backend modificato; restano necessari test e limiti del workspace.

- Le correzioni pregresse dei decoder Parquet rifiutano dati residui,
  dimensioni negative e statistiche malformate anche se non esposte dal lettore;
  INTERVAL richiede componenti rappresentabili nell'unità Arrow, senza perdita
  dei mesi né cambio di segno. La suite distingue gli errori dei decoder dai
  panici intercettati al confine. Le linee sotto la griglia del buffer sono
  trattate come punti per non perdere un buffer di dimensione significativa.
  La chiave HMAC non UTF-8 viene rifiutata dalla lettura comune in validazione.

### Aggiunte

- `geo.make_valid` accetta `mantieni: "tipo_ingresso"` nella config
  del piano JSON, anche tramite CLI e SDK Python: conserva solo le parti
  della dimensione d'ingresso, con tipo semplice per una parte e Multi
  per zero o piu' parti. Nelle collezioni d'ingresso vale la dimensione
  massima; i vuoti non contano come parti scartate. Assente o `"tutte"`
  conserva il comportamento precedente, comprese le GeometryCollection.
  Il resoconto di `data.run` aggiunge ai soli passi con `tipo_ingresso` `losses`,
  categoria stabile `make_valid_dimension_discarded` e conteggi `points`,
  `lines`, `areas`: componenti atomiche scartate, senza valori delle celle.
  I campi preesistenti restano invariati; l'estensione dello schema e'
  facoltativa per i documenti precedenti. Valori dell'opzione non ammessi
  sono rifiutati con `InvalidPlan`.
  Lo schema locale `crates/plenora-cli/schemas/make-valid.schema.json`
  descrive config ed estensione del resoconto; i piani senza opzione
  mantengono anche la forma precedente del resoconto. I consumatori con
  validazione rigida dello schema adottato di `data.run` 3 devono adottare
  l'estensione o validare la proiezione senza `losses` per usare l'opzione.
  Una promozione a MultiPolygon che rende invalida una collezione viene
  rifiutata esplicitamente, senza pubblicare geometrie invalide.
  Limite: contratto/decisione «6+19» non trovato nei documenti e nei
  contratti adottati del repository; nessuna migrazione di `make_valid`
  sul noder, solo filtro successivo alla riparazione attuale.

- checkpoint cooperativo comune ai kernel tabellari e geometrici e
  ai passi di preparazione e materializzazione della pipeline. Il registro
  statico dei kernel controllati e' confrontato con il catalogo completo
  da un test che fallisce per ogni omissione. Le visite a righe, geometrie,
  gruppi e candidati notificano avanzamento cumulativo dentro il passo;
  scansioni WKB a blocchi di al massimo 4.096 celle, altre scansioni
  controllate a ogni visita, null inclusi. Anche ordinamenti, aggregazioni,
  dissolve, sjoin, make_valid, overlay e clip condividono il controllo.
  I consumatori di iteratori interrompibili scartano il risultato parziale
  quando il checkpoint fallisce. Con controllo attivo i percorsi Rayon
  privi di propagazione del contesto usano l'esecuzione sequenziale.
  Gli ordinamenti controllati sono in loco; top_n usa l'ordinamento
  completo, preservando lo spareggio sulla posizione originale.
  Limite cooperativo: una singola chiamata atomica ad Arrow o a un
  algoritmo geometrico di dipendenza termina prima del controllo seguente;
  non e' un limite temporale alla singola geometria. L'avanzamento conta
  visite ripetute, non righe uniche ne' percentuali.

- `geo.dissolve` accetta `group_by` e `aggregations`, con le funzioni
  di `table.aggregate`. Chiavi in ordine naturale; un solo gruppo senza
  chiavi, anche sul vuoto (geometria null, conteggi zero, concat vuota,
  altri aggregati null). Le geometrie null non partecipano all'unione ma
  gli attributi delle loro righe partecipano agli aggregati. La precisione
  resta quella del CRS, a 1 cm; i limiti delle stringhe valgono anche per
  gli aggregati. API Rust `dissolve_by_fields`, piano JSON, CLI e percorso
  condiviso dell'SDK generico (`run`/`arun`, `validate`/`avalidate`),
  con prove Python di esecuzione e rifiuti tipizzati; schema locale `schemas/dissolve.schema.json` della CLI.
  Il resoconto conserva i conteggi di righe in ingresso e in uscita.

- `geo.sjoin` estende i sei predicati esistenti con `dwithin` e
  `distance` finita non negativa, inclusiva e nelle unita' planari del CRS.
  Il confronto usa interi esatti per binary64, senza arrotondare la soglia.
  `join_type` ammette `inner` (default) e `left`; `duplicates` ammette `all`
  (default) e `first`, che sceglie il minimo indice destro. I null non fanno
  match; il left join mantiene le righe senza match con indice destro null.
  `include_right: true` aggiunge gli attributi destri (non le geometrie);
  sugli omonimi applica `right_prefix` e `right_suffix` (default `_right`),
  rifiutando collisioni residue. La config legacy conserva il proprio schema.
  Kernel Rust `spatial_join_complete`, JSON, CLI e SDK generico, con prove
  Python di join left/first, attributi destri e validazione sync/async;
  schema locale `schemas/sjoin.schema.json` della CLI. Gli schemi delle
  due operazioni sono collegati da `schemas/data-run.schema.json`, senza
  modificare le copie adottate dei contratti; schede operative aggiornate.
  Limiti espliciti: dwithin fino a 4.096 coordinate/segmenti per geometria,
  un milione di visite di coppie e confronti di distanza, oltre ai limiti
  autonomi del kernel DE-9IM per ciascuna coppia; first topologico fino a
  un milione di candidati. Superamenti rifiutati, senza risultati parziali.

## [6.2.0] - non rilasciata

### Miglioramenti

- Uguaglianza normalizzata di rappresentazione: ricerca della rotazione
  minima degli anelli in tempo lineare, senza copie per ogni candidato.
  Ordine totale, bit delle coordinate e comportamento delle API esistenti
  invariati, inclusi zeri con segno e pari.
- API Rust `normalize_geometry_with_limits` e
  `geo_equals_with_tolerance_with_limits`: budget cumulativo di lavoro,
  scadenza e annullamento cooperativo tramite checkpoint condiviso GOP-028.
  Nessuna modifica a `predicates::EqualsTopo` o al catalogo delle operazioni.

## [6.1.0] - 2026-11-19

### Correzioni

- GOP-028 nella pipeline e in tutto il workspace: quando scadenza e
  annullamento sono entrambi attivi prevale sempre la scadenza, anche ai
  confini IO, CLI e SDK. Controllo condiviso con i kernel in `plenora-core`.
  Le scadenze dei kernel diventano `Timeout`, come quelle del runner;
  annullamento `Cancelled`, limiti di lavoro e memoria `ResourceLimit`.
  Cambia il comportamento precedente della pipeline, che dava precedenza
  all'annullamento e classificava `DeadlineExceeded` come `ResourceLimit`.

### Aggiunte

- API Rust `general_boolean`: booleane binarie XY su punti, linee, poligoni
  e collezioni anche annidate, unione molti-a-uno e filtro di dimensione.
  Un unico grafo razionale, pubblicazione GOP-015A verificata, ordine canonico
  e limiti cumulativi; nessuna riparazione implicita delle geometrie.
- Densificazione geodetica estesa a Polygon e MultiPolygon, oltre alle linee:
  validazione delle superfici, conservazione dei ruoli degli anelli e budget
  cumulativi per output e validazione.
- API Rust `geodesic_distance`: distanza fra insiemi sull'ellissoide del CRS
  geografico, inclusi gli interni dei poligoni, con errore assoluto certificato
  di 1 cm e limiti espliciti di lavoro, memoria e scadenza.
- API Rust `preserve_shape_measure` per misure ellissoidiche preserveShape
  del percorso rettilineo nello SR originale: lunghezza e area con tolleranze
  esplicite e certificato d'errore, senza cambi di datum. Dominio e limiti
  in `docs/misure-forma-conservata.md`.

- API comune `coordinate_api`, profilo esplicito `standard_v1`: DD, DMS,
  DDM, UTM, MGRS, USNG, GARS e GeoRef sopra i codec esistenti. Datum
  obbligatorio, tabella dichiarativa delle opzioni senza default, coppia
  angolare latitudine/longitudine, estensione e rappresentante delle celle.
  Conversioni scalari e batch atomici, errori tipizzati senza dati con indice
  opzionale, massimo 256 byte per testo e 65.536 elementi per batch.

- API scalare `coordinate_usng`: `format_usng`, `parse_usng`, `UsngDatum`,
  `DecodedUsng` e `UsngError`. NAD83/GRS80 o NAD27/Clarke 1866 espliciti,
  senza trasformazioni; lettere e celle MGRS condivise. Grammatica ASCII
  completa con spazi singoli e suffisso NAD27 obbligatorio; 0..5 cifre,
  troncamento, rappresentante obbligatorio e massimo 27 byte. Dominio UTM,
  regioni polari `unsupported`. TM parametrizzata sugli ellissoidi ammessi.

- API scalare `coordinate_mgrs` WGS84: `format_mgrs`, `parse_mgrs`,
  `MgrsCell`, `DecodedMgrs` e `MgrsError`. Riferimenti completi UTM/UPS,
  precisione esplicita 0..5, troncamento, rappresentante obbligatorio
  `grid_text::CellRepresentative` e limiti interi della cella sorgente.
  UPS ellissoidale nel core; selezione UTM e TM riusate. Grammatica ASCII
  maiuscola senza spazi, zona UTM a due cifre, limite 15 byte.
  USNG e trasformazioni di datum non sono esposti da questa API.

- API scalare `coordinate_utm` WGS84 conforme a GOP-023: `to_utm`,
  `from_utm`, `format_utm`, `parse_utm`, `UtmCoordinate` e `UtmError`.
  Testo canonico `zone hemisphere easting northing`, emisfero N/S,
  risoluzione esplicita 1 m e arrotondamento half-even. Dominio 80S..84N
  con eccezioni Norvegia/Svalbard; fuori dominio errore tipizzato.
  Il prototipo non rilasciato con banda e UPS e' sostituito: nessun
  ingresso con banda, formato UPS pubblico o riconoscimento implicito.
- API Rust `reshape::reshape_with_limits` per GOP-019 planare XY: due
  incroci trasversali interni, sostituzione orientata esatta, pubblicazione
  GOP-015A condivisa e limiti cumulativi. Dettagli in `docs/reshape.md`.
- API Rust `trim_extend::trim_extend_with_limits` per editing planare GOP-018:
  taglio sinistro con guida infinita, raggi terminali selezionabili e modi
  add/move. Costruzioni razionali, pubblicazione e verifica GOP-015A condivise;
  limiti cumulativi, deadline prima della cancellazione secondo GOP-028.
  Dominio, errori e garanzie in `docs/trim-extend.md`.

- API Rust `offset::offset_with_limits` per offset planare orientato GOP-017:
  estremi butt, rounded/bevelled/mitered, limite mitre e tolleranza espliciti.
  Costruzioni razionali e radici certificate, pubblicazione GOP-015A condivisa,
  preservazione degli incroci, limiti cumulativi e interruzione cooperativa.
  Certificati di precisione e rifiuti conservativi descritti in `docs/offset.md`.
- API Rust `polygon_completion_with_limits`: facce non occupate con provenienza
  nuova/esistente, noding comune e pubblicazione nearest-even verificata.
  Errori tipizzati, ordine canonico e deadline sempre prioritaria sulla cancellazione; dominio
  e limiti di qualifica in [completamento](docs/polygon-completion.md).
- API Rust `polygon_boolean`: union, intersection e difference binarie XY
  per Polygon e MultiPolygon con parti disgiunte, con noder ed enumeratore
  dei cicli comuni, budget di lati/facce/anelli e memoria viva. GOP-015A
  con verifica degli anelli costruiti; deadline prima della cancellazione
  secondo GOP-028. Il percorso `topology` esistente resta invariato.

- API Rust `line_boolean` per booleane XY punto/linea e linea/poligono:
  noding razionale e pubblicazione GOP-015A al binary64 piu' vicino,
  meta' al pari, errore massimo di mezza ulp per ordinata costruita.
  Vertici d'ingresso conservati bit per bit; verifica del grafo pubblicato
  con errore tipizzato `InvalidRoundedTopology` per collassi, incroci nuovi
  o inversioni. Risorse, cancellazione e deadline restano errori distinti.

- `extended_algorithms::polygonize_with_limits`: facce del linework sul noder comune con `RelateLimits` e `PredicateError`; polygonize 6.0.0 invariata.

- `extended_algorithms::split_line_with_limits`: split sul noder comune con `RelateLimits` e `PredicateError`; `split_line` 6.0.0 invariata.

- `split_line_with_limits` e `polygonize_with_limits` adottano GOP-015A:
  nodi costruiti al binary64 piu' vicino, meta' al pari, errore massimo
  di mezza ulp per ordinata nelle unita' del CRS, senza soglia metrica.
  Riutilizzano arrotondatore e verificatore delle booleane lineari;
  `PredicateError::InvalidRoundedTopology` rifiuta collassi, nuovi contatti
  e inversioni dopo arrotondamento. Le due API 6.0.0 restano invariate.

- Migrazione DE-9IM al noder razionale comune: eventi senza grafo,
  sweep con filtri inclusivi X/Y e oracolo esaustivo della 1a nei test.
  `RelateLimits` conta ora i test esatti dopo
  entrambi i filtri, le capacita' strutturali vive e aggiunge `max_nodes`
  (duplicati intermedi inclusi, default 10 milioni) e `deadline` (default
  nessuna). Errore distinto `DeadlineExceeded`, categoria Timeout
  nella pipeline. La semantica precedente dei limiti 1a non e' mantenuta.
  Gli ingressi controllati split_line/polygonize sono disponibili; i valori
  BigInt sono addebitati sul bilancio vivo, con le esclusioni documentate
  per scratch privati e capacita' non esposta dal backend.
  Le API pubblicate `evaluate`/`evaluate_validated` conservano backend,
  risultati e default 6.0.0; differenziale con snapshot del tag locale.
- API Rust `predicates::relate_matrix`, `De9imMatrix` e `De9imPattern`:
  accesso alle nove celle, confronto di pattern OGC `TF*012` validati per
  intero e valutazione dei predicati nominati sulla stessa matrice.
  Matrice razionale esatta anche per unioni di collezioni, con precedenza
  dimensionale dichiarata e confine lineare Mod-2. Variante con limiti
  effettivi, prenotazioni strutturali e cancellazione cooperativa.
  I predicati su `De9imMatrix` leggono la matrice esatta anche sui subnormali;
  le due API nominate della 6.0.0 conservano il comportamento pubblicato.
  Nessuna modifica alle booleane o alle operazioni del piano.

## [6.0.0] - 2026-11-15

### Cambiamenti incompatibili

- Rimossi registro e risoluzione degli id storici: analizzatori e runner
  accettano solo gli id del catalogo corrente; ogni altro id e' sconosciuto.
- Rimossi note e istruzioni di migrazione delle release ritirate.
- Riferimenti CLI/SDK allineati al pin contratti
  `38d68b402389855edbcecb7ce57c31e91282cb4e`; delta e deviazioni adottati
  restano nel registro di adozione.

### Sicurezza

- Date e orari da file esterni senza panic ne' valori sbagliati: la CLI
  converte le scadenze chrono in `SystemTime` con confronto esatto e rifiuta
  i valori fuori dominio (`InvalidConfiguration`); il formatter record
  Parquet gestisce DATE e timestamp millis/micros nel dominio chrono e
  restituisce un errore senza valori invece di andare in panic; il rifiuto
  di INT96 avviene sullo schema del footer, prima della conversione Arrow e
  anche senza row group; TIME_MILLIS/TIME_MICROS negativi o oltre il giorno
  sono rifiutati invece di essere convertiti.

## [5.0.0] - 2026-11-14

### Cambiamenti incompatibili

- Python minimo 3.14 per SDK, strumenti, CI e rilascio; ABI stabile cp314.
  Python precedenti non sono piu' supportati: il requisito richiede la major
  5.0.0. `.python-version` e' la fonte unica, verificata in CI.
- Rimossi i fallback per interpreti precedenti e i backport non necessari.

### Rapporti di esecuzione

- C-01: effetti localizzati per campo e chiave nel rapporto Rust e nei risultati
  CLI/SDK sincroni e asincroni, dalla stessa politica dei derivati.
  Estensione component-owned `plenora-data-localized-effects-v1` del risultato
  v2; il manifesto artefatti v3 mantiene il contratto del pin.

### Binding runtime

- Capability reale `plenora.data-tools` (Runtime Binding 2.0, wire 1):
  catalog@2, describe@1, validate@2, run@3; gli entrypoint riusano le API comuni.
- Ammissione e identita del protocollo, errori senza dati, pubblicazioni
  con effetti provati, risultato limitato senza troncamento e vettori del pin.
- Parita Rust, CLI, SDK sync/async e runtime per ogni operazione del catalogo,
  enumerata dalle schede, con gli stessi risultati o rifiuti dichiarati.
- `data.run@3` resta assente da CLI/SDK e `@2` dal runtime, come richiesto
  da DT-ABS-001/002; gli effetti localizzati runtime sono metadati separati
  dal manifesto v3 chiuso.

### Dipendenze

- Prima ondata della politica comune: log =0.4.34, proptest =1.12.0 e
  allineamento delle transitive compatibili nei lock, compresi quelli separati.
- Snapshot approvato del manifesto e checker in `.ci/plenora-dependencies`,
  con verifica Linux in CI; nessuna nuova eccezione locale.
