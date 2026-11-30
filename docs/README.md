# Documentazione

Le guide descrivono le regole e i limiti correnti del codice. Numeri e
inventari derivano dai sorgenti e stanno nei documenti generati; la
cronologia delle modifiche si consulta in Git.

| documento | contenuto |
| --- | --- |
| [Promesse e prove](PROMESSE.md) | comportamenti pubblici, test qualificati, regressioni e oracoli conservati |
| [Errori e limiti 4.0](limiti.md) | Migrazione dell ordine degli assi e censimento |
| [`RELEASE.md`](RELEASE.md) | avvisi di licenza, confezionamento degli artefatti e assenze che bloccano il rilascio |
| [`operazioni.md`](operazioni.md) | riferimento generato delle operazioni, una scheda ciascuna (sorgenti in [`schede/`](schede/)) |
| [`limiti.md`](limiti.md) | registro dei limiti dichiarati: precisione geografica di 1 cm, misure geodetiche, validazione OGC, hash e memoria delle chiavi, tipi e formati |
| [`trim-extend.md`](trim-extend.md) | Taglio ed estensione planare GOP-018: API, precisione, prove e limiti |
| [`reshape.md`](reshape.md) | Reshape planare XY GOP-019: costruzione, precisione e limiti |
| [`offset.md`](offset.md) | Offset planare orientato GOP-017: API, precisione, prove e limiti |
| [`polygon-completion.md`](polygon-completion.md) | completamento planare GOP-020: API Rust, facce, precisione e limiti di qualifica |
| [`topologia.md`](topologia.md) | `geo.make_valid`, `geo.polygonize` e `geo.split` in Rust puro; API diretta DE-9IM, prove e limiti |
| [`buffer-punto.md`](buffer-punto.md) | disco geodetico di un punto: dominio locale, maggiorante di Hausdorff, certificato e risorse |
| [`buffer-proiezione.md`](buffer-proiezione.md) | buffer di linee e superfici con TM locale: certificato, zero, collasso e limiti dell'erosione |
| [`errori.md`](errori.md) | categorie d'errore ed effetto di un errore a metà della scrittura |
| [`runner.md`](runner.md) | il piano, validazione, esecuzione, scadenza, diagnostica, operazioni geo, budget di memoria e limiti del runner |
| [`metadati-arrow.md`](metadati-arrow.md) | metadati Arrow in uscita e in ingresso, identità dei campi, versioni del catalogo |
| [`file.md`](file.md) | formati, GeoParquet, scrittura atomica, piano da file a file, confine di lettura |
| [`cli.md`](cli.md) | la CLI `plenora-data`: uscite, codici, comandi, capacità, deviazioni dai contratti |
| [`crs.md`](crs.md) | CRS integrati, i loro limiti e come aggiungere un codice |
| [`riproiezione.md`](riproiezione.md) | `geo.reproject`: catena, metodi, cambi di datum, griglie NTv2, oracolo |
| [`maggioranti-forma.md`](maggioranti-forma.md) | tabella esaustiva dei metodi inversi, derivazione e limiti dei certificati |
| [`geodetica-coordinate.md`](geodetica-coordinate.md) | API dirette geodetiche e coordinate: certificati, grammatica, categorie e limiti |
| [`misure-forma-conservata.md`](misure-forma-conservata.md) | API Rust di lunghezza e area sul percorso originale, certificati, budget e dominio geografico/Mercator |
| [`../crates/plenora-data-py/README.md`](../crates/plenora-data-py/README.md) | l'SDK Python `plenora-data`: uso, errori, scadenza e annullamento, deviazioni, limiti, aggiornamento dei contratti |

`scripts/check_docs.py` verifica link, ancore, esempi e comandi.

Le schede in `schede/` non si leggono da sole: entrano in `operazioni.md`, e
i loro link sono relativi a questa cartella, non a `schede/`.

La dichiarazione di [Arrow Geometry Semantics 1.0](geometry-semantics.md)
censisce le 25 regole, le deviazioni e il runner dei vettori al pin.

[Geometrie multiple: primaria, selettori, GeoParquet e adozione](geometrie-multiple.md).

[Processo di qualifica](ENGINEERING.md) e [rilascio dal tag](RELEASE.md).
