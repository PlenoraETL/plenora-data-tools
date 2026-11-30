# Processo di qualifica

## Comando unico

La CI Ubuntu e Windows esegue `python scripts/qualifica.py --solo-verifica`.
Servono anche actionlint 1.7.12 e ShellCheck 0.11.0 nel PATH; la CI installa
entrambi. La disponibilita di ShellCheck si verifica esplicitamente prima
di actionlint; uno strumento mancante rende rossa la qualifica.
Il runner raccoglie ogni rosso e restituisce un errore finale; conserva comando,
exit code, durata e log di ogni gate. Un timeout o uno strumento assente non
valgono come verde. Le impronte iniziale/finale rilevano scritture durante
la verifica. Le ricevute e i log restano separati dai prodotti di compilazione.

`--rigenera` puo produrre artefatti in target. Non modifica sorgenti Rust,
fixture, oracoli, soglie o policy. Gli esiti da CI/VM espongono i comandi e
i prerequisiti dei workflow, senza dichiarare eseguite prove ambientali.
Il vecchio `ci_locale.py --piano` resta uno strumento diagnostico dei workflow;
il comando di qualifica e quello sopra.

## Niente registri derivati

Non si versionano fotografie rigenerabili del codice per confrontarle col
codice: conteggi di test, firme, chiamanti, elenchi di kernel, contesti lessicali,
inventari o copie dei grafi delle dipendenze. Il dato corrente si legge dalla
fonte quando serve. I documenti scritti a mano e gli artefatti da distribuire
restano verificabili senza duplicare un registro del sorgente.

Restano pin, rinvii motivati, eccezioni dichiarate delle dipendenze, digest
delle fixture indipendenti, eventuali tetti del codice e oracoli indipendenti.
Gli oracoli GEOS/OGC, i vettori esterni dei contratti, la provenienza dei campi
e i campioni empirici della memoria non si rigenerano dall'output da verificare.
Le prove funzionali degli esempi e degli ingressi restano nella suite.

## La riga che fa rosso

Per un nuovo controllo del prodotto si scrive una modifica di una riga che
lascia verdi l'intera suite Rust e l'SDK ma rende rosso quel controllo.
Senza questa differenza il controllo si elimina con i suoi supporti.
Fatti esterni, decisioni esplicite e artefatti sono classi escluse: il loro
controllo documenta la fonte o la decisione, senza inventare una mutazione.

La raccolta precede le modifiche. Una prova dinamica registra i byte originali,
la riga mutata, i comandi reali, tutti gli esiti e SHA-256 prima/dopo il
ripristino. Un candidato non eseguito non e una prova. Le mutazioni sono
temporanee: nessuna resta nel prodotto consegnato.

## Frequenza e rilascio

### Benchmark brevi e mutazione

`python scripts/bench_notturno.py` costruisce in release ed esegue fixture
fisse generate dai benchmark; `--previous target/bench/previous.json`
confronta una misura precedente della stessa suite. Una warmup esclusa e
sette campioni producono la mediana per scenario. Il comando fallisce per
un errore del benchmark, scenari mancanti, tempi non finiti o regressione
strettamente maggiore del 15%. L'artefatto e `target/bench/current.json`.

Si riusano `bench_filter_sort`, `bench_aggregate`, `bench_joins` (10000 righe;
1000 a destra nel join) e il reticolo di `bench_validazione_multipoligoni`
(100 poligoni). Ogni campione geo ripete il blocco 100 volte e ne misura
il tempo medio; la mediana e sui sette blocchi. La suite geo misura
centroid attraverso WKB, overlay binario, collect,
dissolve con attributi, sjoin e make_valid di una farfalla. Arrow IPC e
Parquet leggono e scrivono 10000 interi; la scrittura include pubblicazione
e cleanup. Fixture in memoria e preparazione dei file letti sono fuori
misura; Rayon usa un thread. Sono 24 scenari, conservando anche le varianti
brevi dei bench tabellari preesistenti.

Il notturno scarica l'ultima baseline non scaduta dello stesso workflow e
ramo, anche da un run rosso, e pubblica `data-tools-bench-v1` per 90 giorni.
La prima corsa dichiara l'assenza di baseline; un errore API non equivale ad
assenza. Il rumore dei runner condivisi puo richiedere una riprova: il gate
non attribuisce automaticamente una regressione al codice. Non confrontare
la misura Windows locale con la baseline Ubuntu del notturno.

La campagna `cargo-mutants` 27.1.0 e osservativa (`continue-on-error`):
mutazioni nei crate, esclusi vendor, esempi e fuzz, test del workspace,
due worker e limite di 300 minuti. La copia include `target/contratti`
preparato prima della campagna e i metadati Git; il job parte da un checkout
fresco, senza prodotti di compilazione da copiare (vedere
[le opzioni di copia di cargo-mutants](https://mutants.rs/build-dirs.html)). L'artefatto `mutanti-<run>` conserva
`mutants.out/`, inclusi `missed.txt`, diff e log; non e un gate del rilascio.
Le [promesse pubbliche](PROMESSE.md) collegano i comportamenti alle prove;
una corrispondenza non dimostra l'assenza di difetti su input non provati.

PR e push su main eseguono la qualifica ordinaria con concurrency e
cancel-in-progress. Il notturno settimanale raccoglie fuzz, coverage, deny,
audit, suite lunghe, oracoli lenti, interoperabilita e soak. Sul tag si
rieseguono CI e notturno nello stesso run prima di pubblicare: vedere
[RELEASE](RELEASE.md).
