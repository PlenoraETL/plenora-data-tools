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

PR e push su main eseguono la qualifica ordinaria con concurrency e
cancel-in-progress. Il notturno settimanale raccoglie fuzz, coverage, deny,
audit, suite lunghe, oracoli lenti, interoperabilita e soak. Sul tag si
rieseguono CI e notturno nello stesso run prima di pubblicare: vedere
[RELEASE](RELEASE.md).
