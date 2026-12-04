# Rilascio dal tag

Il titolare prepara versione e voce datata nel CHANGELOG, committa e mette
il tag `v<versione>` sul commit scelto. Il push del tag avvia `release.yml`.
Non occorre creare prima una GitHub Release o approvare un registro derivato.

## Controlli nel run

Il job identita confronta tag, commit, versione del workspace e changelog.
Lo stesso SHA passa a `ci.yml` e a **tutto** `notturno.yml`. I controlli pesanti
si eseguono nel run del tag: non si accetta un risultato storico su un altro SHA.

La costruzione prepara CLI Linux/Windows, wheel manylinux/Windows, sorgente,
SBOM CycloneDX e manifesto di adozione. Le wheel con sonde e quelle distribuite
sono installate e provate; i pacchetti scaricati sono verificati nuovamente.
La CLI distribuita passa il validatore dei contratti al pin adottato.

La pubblicazione dipende dal successo di identita, CI, notturno, costruzione,
prove abi3 e SBOM. Solo allora produce le attestazioni e la GitHub Release
con i byte del run e le note del CHANGELOG. Un job fallito, annullato o
saltato non autorizza la pubblicazione.

## Avvisi di licenza negli artefatti

CLI ZIP e sorgente tar.gz portano `LICENSES/crate-rust/`; il wheel porta
`<distribuzione>.dist-info/licenses/crate-rust/`. Il manifesto `CRATE.json`
e gli avvisi si costruiscono dal grafo corrente al lock, senza registri
versionati delle dipendenze o copie rigenerabili delle licenze della cache.

`scripts/avvisi_crate.py` legge quattro grafi con Cargo offline: CLI e wheel,
Linux e Windows, archi runtime senza dev/build/proc-macro. I testi dei
pacchetti si raccolgono in `target/avvisi-crate/`. Restano versionati soltanto
i supplementi indipendenti in `assurance/licenze-supplementari/`, con URL,
blob Git e SHA-256 della fonte. Un testo mancante o alterato blocca il rilascio.
La licenza dei crate del prodotto viene dalla `LICENSE` di famiglia alla radice.

```sh
cargo fetch --locked
python scripts/avvisi_crate.py
python scripts/licenze_artefatto.py --tipo wheel --input dist/pacchetto.whl --output dist/pacchetto.whl
python scripts/check-licenze-artefatto.py --tipo wheel --input dist/pacchetto.whl
```

Gli avvisi si inseriscono prima di installare e attestare il wheel, aggiornando
RECORD. Gli archivi CLI mantengono il bit eseguibile; il sorgente conserva i
modi di `git archive`. La verifica dei pacchetti richiede la cache Cargo al lock
e i supplementi indipendenti, anche nel job finale di pubblicazione.

## Verifica locale e rinvii

`python scripts/qualifica.py --solo-verifica` esegue i controlli locali e salva
log, tabella e verbale JSON in `target/qualifica/`. `--rigenera` raccoglie gli
artefatti locali; non riscrive Rust, oracoli, fixture, pin o policy.
Un esito `locale_verde_con_rinvii` non e una qualifica del rilascio:
ogni voce `da CI/VM` conserva comando, ambiente e matrice del workflow.

Linux, manylinux, fuzz nightly, coverage e RustSec richiedono gli ambienti
del notturno/rilascio. La matrice completa dei metadati e gli oracoli Parquet
esterni sono nel notturno; i corpus Apache sono fissati per commit e gli
scrittori per versione e hash. Gli oracoli GEOS/OGC restano indipendenti.
La suite lunga usa opt-level 1 con debug assertions e overflow checks attivi;
non riduce i casi e avvia esplicitamente anche la matrice ignorata per default.
Il benchmark DBSCAN da 100k punti gira su Linux nel notturno. Il test ignorato
per la divergenza del vendor `concave_hull` resta un rinvio motivato in
[limiti](limiti.md#concave-hull-regola-di-scavo), senza modificare il test.
Le campagne esterne dei contratti (incluse le mutazioni dei messaggi) girano
nel notturno; la qualifica ordinaria usa `--senza-prove-esterne` e verifica
comunque pin, copie, schemi, adozione e comportamento della CLI.
Il soak ripete dieci cicli completi SDK in interpreti isolati: non e una
misura di memoria di un singolo processo lasciato vivo indefinitamente.

## Workflow conservati e ritirati

`ci.yml` ha due job, qualifica Ubuntu e Windows: non serve un terzo job
nativo, poiche libzstd viene compilata dal normale compilatore C del runner.
`notturno.yml` gira ogni settimana, a richiesta e dal rilascio.
`interop.yml` resta come workflow riusabile e manuale per il produttore IO
risolto alla release stabile e poi fissato a SHA nella ricevuta.
`fuzz.yml`, `coverage.yml`, `supply-chain.yml`, `sdk-python.yml` e `rilascio.yml`
sono ritirati; i controlli passano rispettivamente al notturno, al comando
unico della CI e a `release.yml`.

## Costruzione riproducibile

Gli artefatti Linux di release (wheel manylinux_2_34 cp314, wheel delle prove
con la feature `sonde-di-prova`, CLI) si costruiscono con `Dockerfile.release`:
immagine `manylinux_2_34` fissata per digest, compilatore 1.98.1, maturin
1.16.0, `SOURCE_DATE_EPOCH` dalla data del commit, `--remap-path-prefix` e strip
dei simboli. `scripts/costruzione_riproducibile.py --doppia` costruisce due
volte senza cache e pretende gli stessi nomi e gli stessi byte: lo fa la prova
a secco (`workflow_dispatch`); sul tag il job `costruzione (ubuntu-latest)`
costruisce una volta con la stessa immagine e gli stessi flag (regola del
05/12: la prova non si ripaga a ogni release). Gli artefatti Windows restano costruiti una volta sul runner e
attestati: non sono dichiarati riproducibili. Regola di famiglia (04/12/2026).

## Prova a secco del rilascio

`Rilascio dal tag` parte anche a mano (`workflow_dispatch`, dal ramo scelto):
stessi job di identita', CI, controlli e costruzione, con la versione del
workspace al posto del tag. Sul dispatch non si attesta e non si pubblica:
gli asset composti restano nell'artefatto `prova-a-secco-<versione>` del run.
E' il modo di provare il percorso di rilascio prima di spingere il tag; un
rosso qui e' un difetto del processo trovato senza bruciare un tag.
