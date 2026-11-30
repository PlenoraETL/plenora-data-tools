# Oracolo di composizione della primaria

I tredici JSON si leggono da `target/contratti/vectors/primary-composition-v1/`,
preparato e verificato da `scripts/contracts_checkout.py` al pin di adozione.
La regola è PRIM-006 di Arrow Primary Geometry 1.0; lo stato atteso e il
canone sono dati dei vettori, non calcolati dal codice sotto prova.
Il test li applica anche invertendo gli ingressi e rimappando la provenienza.
