# Firewall e WAF — Fasi

Regola per ogni fase: test insieme al codice, `cargo fmt`, `cargo clippy -- -D
warnings`, `cargo test` verdi, nessun test esistente modificato per farlo passare.

## F1 — Motore delle regole

| ID | Contenuto | Gate |
|---|---|---|
| 1.1 | `net.rs`: voci, normalizzazione, insiemi a intervalli con la voce che ha corrisposto | confronto con un oracolo lineare su indirizzi casuali, bordi di ogni subnet |
| 1.2 | `geo.rs`: lettura del DB, validazione, età | DB di prova generato dai test; file troncati e corrotti |
| 1.3 | `config.rs`: parser rigoroso con numero di riga e suggerimenti | tabella di file validi e non validi, per componente e per chiave; fuzz |
| 1.4 | `path.rs`: chiusura delle letture | proprietà: ogni sequenza di trasformazioni sta nell'insieme o la richiesta è rifiutata |
| 1.5 | `policy.rs`: compilazione e decisione pura | tabelle di verità; monitor/enforce; path più lungo; deny generale |
| 1.6 | `store.rs`: cartella, stato dei file, ricarica con antirimbalzo | file creati, modificati, rotti, cancellati, cartella sparita, nomi duplicati |

## F2 — Agganci e revoca

| ID | Contenuto | Gate |
|---|---|---|
| 2.1 | Flag del server, avvio, attività di ricarica | cartella assente ⇒ errore; nessuna cartella ⇒ percorso invariato |
| 2.2 | control: bore e SSH, monitor con descrizione del tunnel | integrazione |
| 2.3 | vhost: tre ingressi, ogni richiesta, proxy fidati | integrazione con keep-alive e WebSocket |
| 2.4 | porte: nativo e SSH, porta con file mai casuale | integrazione |
| 2.5 | admin, fast link, web transfer | integrazione |
| 2.6 | secret (nativo e `-L`), VPN, jump | integrazione |
| 2.7 | revoca delle connessioni aperte | integrazione per ogni componente |

## F3 — Osservabilità

| ID | Contenuto | Gate |
|---|---|---|
| 3.1 | `events.rs`: aggregazione, tetti, contatori orari, log e rilettura | inondazione di path e di IP; riavvio |
| 3.2 | API `firewall`, `firewall/events`, `firewall/summary`, `firewall/check` | forma JSON, filtri, autorizzazione |
| 3.3 | Pannello: regole, eventi, riepilogo, prova; scudo nelle tabelle | test UI, contenuto ostile mostrato come testo |

## F4 — WAF

| ID | Contenuto | Gate |
|---|---|---|
| 4.1 | Generatore dal CRS, dati versionati | rigenerazione identica; regole non mappabili ⇒ errore |
| 4.2 | Catalogo delle 46 regole, configurazione, fusione per path | tabella nomi/azioni confrontata con l'elenco AWS salvato |
| 4.3 | Decodifiche e componenti della richiesta | vettori per ogni decodifica |
| 4.4 | Motore su testa della richiesta | per ogni regola: casi che scattano e casi legittimi |
| 4.5 | Body: raccolta, trattenimento, rilascio, `100-continue` | frammentazioni diverse, stesso esito; streaming non bloccato |
| 4.6 | Set ip-reputation | liste assenti, vuote, corrotte |
| 4.7 | Costo | corpus avversario entro il tetto |

## F5 — Porte HTTP, limiti e ban

| ID | Contenuto | Gate |
|---|---|---|
| 5.1 | `paths` sulle porte, nativo e SSH, relay e QUIC | keep-alive, TLS terminato e non |
| 5.2 | `rate-limit` generale e per path | finestra, `except`, `429` con `Retry-After` |
| 5.3 | `ban` | soglia, scadenza, `except`, azzeramento |

## F6 — Dati e automazione

| ID | Contenuto | Gate |
|---|---|---|
| 6.1 | `bore firewall update` (paesi, liste), `--every` | server HTTP di prova: errore, file corrotto, scrittura atomica |
| 6.2 | `bore firewall check` e `rules` | casi del manuale |
| 6.3 | Script: regole dal CRS, elenco AWS, freschezza | esecuzione reale |
| 6.4 | Workflow settimanale, gate di release, dati nell'immagine | `actionlint`, build dell'immagine |

## F7 — Consegna

| ID | Contenuto | Gate |
|---|---|---|
| 7.1 | Gate di prestazioni | tre confronti di `overview.md` |
| 7.2 | Manuale in italiano, tabella di tutte le regole, esempi per la produzione | ogni esempio è un file provato dai test |
| 7.3 | README, `INVARIANTS.md`, `CLAUDE.md`, compose | test di allineamento |
| 7.4 | Revisione avversaria, regressione completa, netns | tutto verde |
| 7.5 | Unione su `dev`, preparazione 2.0.0 | versione, note |
