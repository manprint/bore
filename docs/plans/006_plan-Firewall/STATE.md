# Stato — Firewall e WAF (2.0.0)

Branch `waf`, da `dev` @ `f908c25`. Aggiornare questo file a ogni unità chiusa.

| Fase | Stato | Commit | Note |
|---|---|---|---|
| Piano | fatto | — | overview, phases |
| F1 | fatto | "server-side rules" | motore in `src/firewall/`, 90 test unitari |
| F2 | fatto | "server-side rules" | `tests/firewall_test.rs` (18), `tests/firewall_ssh_test.rs` (5) |
| F3 | fatto | "dashboard section" | API `firewall`, `/events`, `/summary`, `/check`; pannello `panels/firewall.js`; scudo nelle altre tabelle |
| F4 | da fare | | |
| F5 | da fare | | |
| F6 | da fare | | |
| F7 | da fare | | |

## Fatti accertati (non ripetere la ricerca)

- CRS 4.32.0 è l'ultima versione (2026-12-29). Regole usate: 913, 920440, 930, 931,
  934110, 941, 944.
- Elenco AWS: 3 + 23 + 20 = 46 regole. In `count` per scelta di AWS:
  `AWSManagedIPDDoSList`, `Java4Shell_*` (4), `Ruby2Shell_*` (3), `ApacheMod_HTTP2`.
- Java4Shell (CVE-2026-114938): valore Base64 lungo almeno 65, lunghezza mod 64 in
  {1,2,3}, uno o due `=` finali non oltre quel resto. Mai prodotto da un encoder.
- Ruby2Shell (CVE-2026-132825): campo `_method` (form, multipart, o header di
  override) con almeno 21 byte `0xDF`.
- React (CVE-2025-55182): firma pubblicata nel bollettino AWS-2025-030.
- Spamhaus DROP: uso gratuito, nessuna licenza di ridistribuzione, al massimo uno
  scaricamento l'ora.
- DB-IP Lite: mensile, `dbip-country-lite-AAAA-MM.mmdb.gz`, CC BY 4.0.
- I test possono usare `127.0.0.0/8` come sorgenti diverse senza privilegi.

## Scelte fatte durante il lavoro

- `guard::during` è una struct, non una `async fn`: una `async fn` teneva più copie
  dello stato del tunnel (55 KB invece di 18 per connessione, overflow dello stack
  nei test in debug). Chi la usa passa la chiamata direttamente come argomento,
  senza una variabile in mezzo.
- Fast link: chi scarica e non è più ammesso viene chiuso al primo byte successivo
  (il suo stream è in mano all'attività di chi carica).
- Le visite `http://` che bore rimanda a `https://` non passano dal firewall: il
  rimando non dice nulla del sito, e la richiesta vera arriva subito dopo.
