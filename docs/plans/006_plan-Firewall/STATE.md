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
| F7 | fatto | "judge a request head", "final measurements", "release: 2.0.0" | revisione avversaria, misure con i binari dell'immagine, 12 script netns, testo del rilascio in `RELEASE_2.0.0.md` |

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
- Confronto con la 1.7.1 (`f908c25`): `scripts/perf/firewall_bench.sh` con i binari delle
  due immagini Docker (musl e mimalloc), primo giro scartato, ordine invertito a ogni giro.
  La colonna è la media delle differenze nello stesso giro.

  | | 1.7.1 | senza firewall | IP, paesi, path | WAF in `block` |
  |---|---|---|---|---|
  | vhost, 1 visitatore: latenza | 29,1 µs | -0,7% | +0,7% | +9,3% |
  | CPU del server per richiesta | 12,3 µs | -0,6% | +3,7% | +25% |
  | vhost, 32 visitatori: richieste/s | 122.885 | -0,1% | -1,9% | -7,1% |
  | CPU del server per richiesta | 22,9 µs | +0,3% | +6,6% | +35% |
  | vhost, una connessione per richiesta: richieste/s | 14.688 | +0,1% | -0,2% | -0,3% |
  | CPU del server per richiesta | 123,7 µs | +1,0% | +6,1% | +18% |

  | | 1.7.1 | senza firewall | solo indirizzi | con `paths` |
  |---|---|---|---|---|
  | porta, 1 visitatore: latenza | 26,9 µs | -0,2% | -0,1% | +7,7% |
  | porta, 32 visitatori: richieste/s | 130.276 | -0,4% | -0,6% | -6,3% |
  | CPU del server per richiesta | 17,6 µs | +0,5% | +1,3% | +35% |
  | una connessione per richiesta: CPU | 169,5 µs | +0,3% | +1,6% | -28% |

- Banda, 8 GB per 10 giri, ogni programma su core suoi: scaricando 4,2 GB/s la 1.7.1, 4,0
  senza firewall, 4,3 con le regole; caricando 3,1 / 3,0 / 3,0. CPU per GB uguale entro il
  3%. Il singolo giro oscilla del 30% per tutti.
- Con la glibc (build locali) la banda va a caso tra 1,5 e 5 GB/s, anche nella 1.7.1: le
  memorie da 256 KB sono restituite al sistema e riprese a ogni giro. Con
  `GLIBC_TUNABLES=glibc.malloc.trim_threshold=1073741824` sparisce. Le immagini e i binari
  Linux pubblicati usano mimalloc. Per questo il confronto va fatto con quelli.
- Da guardare in futuro, non riguarda il firewall: una connessione nuova a una porta pubblica
  costa 47 µs di CPU in più di una che passa dal percorso HTTP (`paths`).

## Che cosa ha trovato la revisione finale

Rilettura di tutta la differenza con la 1.7.1 come la leggerebbe chi vuole entrare. Ogni
punto ha un test, visto fallire prima della correzione.

- La prima testa era giudicata **insieme ai byte letti dopo**. Dietro un proxy fidato, un
  contenuto con dentro una riga `X-Forwarded-For` parlava per un altro visitatore: `200` al
  posto di `403`. Ora la testa finisce dove la fa finire il `RequestGate`, e un giudizio dato
  in anticipo vale solo per la testa identica (FW-5 in `INVARIANTS.md`).
- Una riga vuota prima della prima richiesta a una porta con `paths` dava `400`.
- Con due `Content-Type`, o con uno che i server leggono in modo diverso, un form passava per
  XML, di cui non si guarda tutto.
- Due rifiuti contati da thread diversi con gli orologi scambiati facevano andare sotto zero
  il conto di un ban.
- Un panico durante la rilettura dei file avrebbe fermato l'aggiornamento in silenzio.
- `ssh_gateway_test.sh` falliva una volta su cento: cercava `n1` nel log, e ogni tanto c'è
  nell'impronta della chiave.

Prove di durata: 340.000 connessioni, regole cambiate 24 volte sotto carico: descrittori fermi
a 15, memoria stabile a 76 MB come la 1.7.1. Client 1.7.1 contro server 2.0.0: tutto funziona.

Fuori da Linux x86_64, con i sorgenti finali e Rust 1.101:

| Dove | Come | Risultato |
|---|---|---|
| Windows | `clippy` su tutto, test del firewall con Wine | puliti. Il solo test sul percorso UDP diretto non passa, come tutti gli altri test QUIC sotto Wine |
| ARM a 32 bit | test del firewall con QEMU, anche quelli in rete | puliti, salvo quelli fermati dal difetto a 32 bit qui sotto |
| macOS, Android | `clippy` su tutto | puliti; i test girano solo nella CI |
| Rust 1.89 | `cargo check` con le tre combinazioni di feature | compila |

## Trovato per strada, fuori dal firewall

C'era già nella 1.7.1 e non è stato toccato.

- **`ci/test.bash` esce con 0 anche quando i test falliscono tre volte su tre**: dopo un `if`
  senza rami presi `$?` vale 0. Quindi `gate-cross` di `release.yml` (musl, ARM e Windows
  senza feature) non può fermare un rilascio per un test fallito. Si corregge leggendo `$?` in un
  ramo `else`, ma prima vanno sistemati i due punti seguenti, che oggi nasconde.
- Senza la feature `udp` falliscono tre test che ne hanno bisogno e non lo dicono:
  `a_relay_only_public_tunnel_reports_the_relay_path_not_unknown`,
  `secret_provider_trip_keeps_its_live_direct_path`,
  `secret_consumer_on_direct_survives_a_server_outage`.
- **A 32 bit un server con `--web-transfer-base-url` non parte**: il limite predefinito di 1 TiB
  per offerta non sta in un `usize`. Si evita con `--web-transfer-max-offer-bytes 4294967295`.
- `tests/vhost_test.rs` aspetta che si liberi la porta di controllo del server di prima, non quella
  HTTP: ogni tanto un test trova `Address already in use`.

## Dopo la 2.0.0: dashboard rivista (2026-12-30)

Chiesta dopo le prime ore in produzione, con i dati veri davanti.

| Che cosa non andava | Che cosa c'è ora |
|---|---|
| richieste illeggibili (`%E2%80%9D,1)%E2%80%A8%23If...`) | testo decodificato e che cosa cercavano (`request.js`); il testo registrato passa da 200 a 400 caratteri |
| grafico senza legenda né numeri | `chart.js`: legenda, assi, ore, lettura di ogni barra, clic sugli eventi |
| eventi senza pagine (500 righe insieme) | 40 per pagina, `limit` e `offset` lato server |
| *every other vhost* non diceva quali | i nomi, in `protects` |
| nessun modo di sapere quante richieste **passano** | `traffic.rs`: per componente, ora, paese, indirizzo. Senza, "98 da bloccare" non dice se sono tante |
| niente su un sito solo | scheda *Vhosts*, sette pagine per sito |

Errori trovati nel resto della dashboard, e corretti:

- `badge`, `table`, il dettaglio di una riga e la configurazione passavano da `escapeHtml` un testo
  messo con `textContent`: `object-src 'self'` si leggeva `object-src &#39;self&#39;`, due volte
  nel dettaglio di un vhost.
- *Last hour* contava ore intere nel riepilogo e secondi negli eventi: 7 contro 5 nello stesso
  momento. Ora sono ore intere per entrambi.
- Due rientri della pagina Metrics e l'errore di una sezione usavano `style=` nell'HTML, che la
  CSP della dashboard blocca.
- Le righe degli eventi arrivati nello stesso secondo non avevano un ordine fisso: con le pagine
  una riga poteva ripetersi o sparire.

Costo di `traffic.rs`, misurato contro il binario pubblicato della 2.0.0 (`ARMS=off,rules LOADS=32`, 6
giri per parte, ordine alternato): la CPU in più dovuta alle regole passa dal 6,2% al 7,5%, cioè 0,3 µs
per richiesta; latenza uguale entro il rumore. Con un solo mutex per componente era l'8,6%, con
punte nel p99: da qui gli otto registri, dove si scrive nel primo libero. Senza firewall non cambia
niente.

**Persistenza.** Con `--firewall-log` un riavvio non fa perdere niente, salvo i limiti (`FW-17`):
`traffic.json` (chi è arrivato in 7 giorni, i ban) ogni minuto e allo spegnimento, `history.json` (un
anno di totali giornalieri, senza indirizzi) a mezzanotte UTC. Niente database: SQLite servirebbe
solo per ricerche libere su mesi di eventi, e porterebbe codice C in ogni piattaforma. I giorni si
ricavano dalle ore già ricordate, quindi non costano nulla per richiesta.

**2.1.0, pubblicata e in produzione il 2026-12-30** (tag su `2806244`, testo in `RELEASE_2.1.0.md`).

- La prima prova generale è fallita: a parità di conteggio le righe della dashboard uscivano nell'ordine
  di una `HashMap`. In locale il test passava per caso; corretto in `2806244`.
- L'aggiornamento della produzione ha fermato il server per circa 1 minuto e 40 secondi. La causa non
  era la versione: aggiungendo il container `bore-firewall-update` in fondo al `compose.yml`, l'ultima
  riga di `volumes` di `bore-server` (la chiave SSH) era finita sotto il nuovo servizio. Il server già
  avviato non se ne accorge: si vede solo quando il container viene ricreato, e anche il ritorno alla
  2.0.0 falliva. Dopo ogni modifica a un `compose.yml` confrontare `docker compose config` con i
  mount del container in funzione, e provare la configurazione della produzione, non solo l'immagine.

**Dopo la 2.1.0** (31 dicembre): in produzione le regole sono in vigore, solo da un paese; il WAF conta
soltanto. `scripts/firewall/monitor.py` conserva 60 giorni di dati per decidere quali regole mettere in
`block` (manuale, §10.4). La produzione intera è descritta in `docs/deploy/deploy-prod-bore.md`.

**2.2.0, pubblicata e in produzione il 2026-12-31** (tag su `68fc0bb`): la console rifatta. Non è del
firewall; le note sono in `docs/frontend/RELEASE_2.2.0.md`, la guida in `docs/frontend/CONSOLE.md`.
Provata in produzione con tunnel di ogni tipo, poi tolti. Che cosa ha insegnato:

- I posti UDP della produzione sono 8 (`--udp-memory-budget 512MiB`): con le prove erano finiti, e la
  console diceva solo `relay`. Ora dice perché.
- I file `jump/` e `vpn/` risultavano senza niente da proteggere: si cercava la porta SSH, e il nome
  con `vpn:` davanti.
- La prima esecuzione del rilascio è fallita su `outage_netns_test`: `transfer listener` non ha mai
  risposto, 60 prove da 19,4 s l'una anche se ognuna ha un limite di 6. In locale 25 esecuzioni su 25
  e 720 trasferimenti senza un errore; rilanciata, è passata. L'ipotesi è un disco fermo su quella
  macchina (ogni trasferimento fa `fsync`), **non dimostrata**: ora lo script stampa i log.

## Da fare dopo la raccolta dei dati

Rimandati dall'utente il 2026-12-31: si fanno quando ci sono abbastanza dati (revisione prevista per il
10–15 gennaio 2027, manuale §10.4). **Niente di questo è scritto né in produzione.**

- [ ] **1. Filtro nel kernel, davanti a bore.** Da decidere con i dati: quante connessioni nuove al
  secondo lasciar passare dall'estero, in tutto. Proposta: 30, così bore continua a vedere gli
  attacchi; con 0 non li vedrebbe più.
- [ ] **2. Porta 22 chiusa dall'estero.** Da decidere: all'estero basta Tailscale per SSH, o serve una
  lista di indirizzi? **Tailscale va provato prima di chiudere.** L'IP di casa è dinamico: si ammette
  il paese, mai l'indirizzo.

**Come farli** (discusso con l'utente, che preferisce un container a un servizio systemd):

- Un container nella rete della macchina con il solo permesso `NET_ADMIN`, **non** `privileged`.
  Acceso, le regole ci sono; spento, no. Lo garantisce il kernel: una tabella nftables con `flags owner`
  sparisce quando finisce il programma che l'ha creata. Provato in locale, in una rete isolata (kernel
  7.0, nft 1.1.3, tenendo aperto `nft -i`): sparisce anche dopo `kill -9`, e un altro programma non può
  cancellarla. Sul kernel 6.8 della produzione è ancora da provare.
- Regole in `firewall/kernel.yml`, con formato, liste e database dei paesi di bore, e `mode: monitor`.
  Solo sull'interfaccia pubblica: Docker e Tailscale non si toccano. In `prerouting`, prima di
  conntrack: ciò che si scarta non occupa posti.
- Italia e le VM passano sempre. Dall'estero: TCP di bore fino alla soglia, UDP di bore e porta 22
  scartati. Si giudicano solo le connessioni nuove: quelle aperte, SSH compreso, restano.
- conntrack non sta nel container, che non può scrivere in `/proc/sys`: file fisso in `/etc/sysctl.d`
  (131.072 posti; un'ora per le connessioni ferme) e modulo caricato all'avvio, o il valore si perde.
  Non urgente: 87 posti usati su 65.536.
- Ordine: attacco simulato in locale, con e senza; qualche giorno in `monitor`; poi attivo, porta 22 per
  ultima e con spegnimento automatico dopo 10 minuti se nessuno conferma.
- Non protegge da un attacco che riempie la banda: lì può fare qualcosa solo il fornitore.

## Per il futuro

- Una richiesta rifiutata per il suo **contenuto** ha già aperto una connessione verso
  l'applicazione. Se il contenuto è già arrivato con la testa si potrebbe giudicarlo prima. Chi
  insiste è comunque fermato da `ban`.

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
