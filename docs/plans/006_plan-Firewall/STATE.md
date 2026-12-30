# Stato — Firewall e WAF (2.0.0)

Branch `waf`, da `dev` @ `f908c25`. Aggiornare questo file a ogni unità chiusa.

| Fase | Stato | Commit | Note |
|---|---|---|---|
| Piano | fatto | — | overview, phases |
| F1 | fatto | "server-side rules" | motore in `src/firewall/`, 90 test unitari |
| F2 | fatto | "server-side rules" | `tests/firewall_test.rs` (18), `tests/firewall_ssh_test.rs` (5) |
| F3 | fatto | "dashboard section" | API `firewall`, `/events`, `/summary`, `/check`; pannello `panels/firewall.js`; scudo nelle altre tabelle |
| F4 | fatto | "web application firewall" | 46 regole in `src/firewall/waf/`; test del CRS, attacchi per regola, richieste oneste; body in `RequestGate`; `scripts/perf/firewall_bench.sh` |
| F5 | fatto | "limits, bans and paths" | `limiter.rs`, `port.rs`; `RequestRules::of_port`; ban in dashboard |
| F6 | fatto | "the bore firewall command" | `update.rs`, `cli.rs`; `check_aws_rules.py`; `firewall_rules.yml`; dati nell'immagine e in `bore-firewall-data.tar.gz`; manuale provato da `cli/manual.rs` |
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

## Misure (PC locale, loopback, 2026-12-30)

- Una richiesta ostile di 8 KB di body costa al WAF al massimo ~1 ms; una testa di
  64 KB fatta apposta al massimo ~9 ms, e solo se `SizeRestrictions_*` non blocca.
- Vhost, 1 connessione: 1.7.1 28,3 µs di latenza mediana; senza firewall 27,9; con IP,
  paesi e path 28,7; con tutto il WAF 31,7. CPU del server per richiesta: 11,9 /
  11,4 / 12,4 / 15,7 µs.
- Vhost, 32 connessioni: 141.535 richieste/s la 1.7.1, 140.986 senza firewall,
  138.923 con le regole, 130.779 con il WAF.
- Banda (4 GB in una richiesta): nessuna perdita in nessun caso; il rumore del
  loopback è più grande delle differenze.

## Scelte fatte durante il lavoro

- `guard::during` è una struct, non una `async fn`: una `async fn` teneva più copie
  dello stato del tunnel (55 KB invece di 18 per connessione, overflow dello stack
  nei test in debug). Chi la usa passa la chiamata direttamente come argomento,
  senza una variabile in mezzo.
- Fast link: chi scarica e non è più ammesso viene chiuso al primo byte successivo
  (il suo stream è in mano all'attività di chi carica).
- Le visite `http://` che bore rimanda a `https://` non passano dal firewall: il
  rimando non dice nulla del sito, e la richiesta vera arriva subito dopo.
- WAF: i modelli del CRS usati, cambiati o lasciati fuori, con il perché, sono nelle
  tabelle di `scripts/firewall/update_crs.py`; i test del CRS non superati apposta in
  `GIVEN_UP` di `waf/tests.rs`.
- WAF: un path leggibile in più modi prende, regola per regola, l'azione più severa.
- Body: la richiesta già in parte al backend e poi rifiutata riceve il `403` di bore,
  tranne quando il backend ha già risposto: allora la connessione si chiude e basta.
- Porte con `paths` fatte con SSH: ogni visitatore ha la sua attività (chi non chiede
  nulla non ferma gli altri), ma i canali si aprono uno alla volta come prima.
- `bore firewall update` non tocca mai un file che non ha scritto lui: né il DB di un
  altro produttore, né una lista fatta a mano. Per farglielo gestire si cancella il file.
- Il controllo delle regole WAF non ferma un rilascio: un tag non si può spostare, e un
  CRS uscito quella mattina costerebbe un numero di versione. Ci pensa il workflow
  settimanale, che propone le novità con una pull request.
- Lista degli scanner: Maltrail (MIT). Il file `mass_scanner.txt` di Maltrail e IPsum
  si possono ridistribuire; Spamhaus DROP no (`--to-share` lo lascia fuori).
- `Retry-After` è arrotondato in su a uno di 16 valori: la riga di stato resta un
  testo statico in tutto il percorso dei vhost.
- `waf: count` (tutti i set) senza nessuna lista di indirizzi è un errore, come
  `country:` senza il suo DB: le liste arrivano con l'immagine o con
  `bore firewall update`.
