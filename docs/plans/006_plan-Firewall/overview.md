# Firewall e WAF lato server — Panoramica del piano

Release di destinazione: **2.0.0**. Branch: `waf`.
Stato e avanzamento: [STATE.md](STATE.md). Fasi e gate: [phases.md](phases.md).

## Obiettivo

Chi amministra il server decide **chi può raggiungere cosa**, con file di
configurazione in una cartella. Tutto è opzionale: senza cartella, o senza il
file di un componente, bore si comporta **esattamente** come la 1.7.1.

Requisiti dell'utente (sintesi fedele della conversazione):

- Tutto lato server. Client bore e client SSH non cambiano; nessuna modifica al
  protocollo.
- Una cartella `firewall/`: un file per vhost (nome = sottodominio) e per porta
  pubblica, più file per dashboard, porta di controllo, fast link, web transfer,
  tunnel secret, VPN e jump host.
- Blocco per IP, subnet, paese; path specifici come in nginx; eccezioni per path.
- Modalità di sola osservazione, con dettaglio di chi verrebbe bloccato.
- Sezione dedicata nella dashboard: regole applicate ed eventi. Sola lettura.
- WAF sui soli vhost: i tre set che AWS attiva di base, ogni regola in `count` o
  `block`.
- Test minuziosi, in particolare su parser e regole.
- Script automatici per aggiornare regole, DB dei paesi e liste, così che ogni
  release parta aggiornata.
- Documentazione in italiano, completa, con esempi pronti per la produzione.
- Nessun impatto su banda e latenza.

## Cartella

```
firewall/
  lists.yml              gruppi riutilizzabili (list:nome)
  control.yml            chi può usare bore: client bore e SSH
  admin.yml              dashboard e API admin
  fastlink.yml           fast link
  webtransfer.yml        pagine e WebSocket del web transfer
  vhosts/<label>.yml     un vhost              vhosts/_default.yml
  ports/<porta>.yml      un tunnel pubblico    ports/_default.yml
  secret/<id>.yml        consumer di un secret secret/_default.yml
  vpn/<id>.yml           chi si collega a una VPN   vpn/_default.yml
  jump/<alias>.yml       chi usa un jump host  jump/_default.yml
  country.mmdb           DB dei paesi
  reputation/*.txt       liste di IP per il set ip-reputation
```

## Formato di un file

```yaml
mode: enforce            # enforce (predefinito) | monitor
status: 403              # risposta HTTP a chi è bloccato: 403 | 404
allow: [country:IT, list:ufficio]
deny:  [203.0.113.0/24]
paths:
  - path: /admin
    allow: [list:ufficio]
    status: 404
  - path: /webhook
    allow: [any]
waf:                     # solo vhosts/
  ip-reputation: block
  known-bad-inputs: block
  core:
    action: block
    rules: { SizeRestrictions_BODY: count, NoUserAgent_HEADER: disabled }
  except: [list:ufficio] # chi il WAF non guarda; anche in un path
rate-limit: { requests: 300, per: 1m, except: [list:ufficio] }
ban: { after: 20, within: 10m, for: 1h, except: [list:ufficio] }
```

Voci ammesse nelle liste: IP, subnet, `country:XX`, `continent:XX`,
`list:nome`, `private`, `any`.

| Chiave | vhosts | ports | admin, fastlink, webtransfer | control, secret, vpn, jump |
|---|---|---|---|---|
| `mode`, `allow`, `deny`, `rate-limit`, `ban` | sì | sì | sì | sì |
| `status` | sì | con `paths` | sì | no (non c'è una risposta HTTP) |
| `paths` | sì | sì, la porta diventa solo HTTP | no | no |
| `waf` | sì | no | no | no |

Una chiave fuori posto è un errore, mai ignorata.

## Decisioni

| ID | Decisione | Perché |
|---|---|---|
| D1 | `--firewall-dir` / `BORE_FIREWALL_DIR`. Non impostata ⇒ `Server.firewall = None` e ogni aggancio è un `if let Some(..)`: nessun wrapper, nessun timer, nessuna copia. | «se i file non ci sono, tutto funziona esattamente come adesso» |
| D2 | Impostata ma cartella assente all'avvio ⇒ il server non parte. Se sparisce dopo ⇒ restano le ultime regole, errore nei log e in dashboard. | un volume montato male non deve togliere la protezione in silenzio |
| D3 | Il file specifico **sostituisce** `_default.yml`, non si somma. | approvata |
| D4 | `deny` vince sempre; quello generale vale su ogni path. Con `allow` entra solo chi è in elenco. L'`allow` di un path sostituisce quello generale. Tra più path vince il più lungo. | approvata |
| D5 | Paese sconosciuto ⇒ non corrisponde a nessun `country:`. Con `allow: [country:IT]` resta quindi fuori. | approvata |
| D6 | **Un path si legge in tutti i modi in cui un backend potrebbe leggerlo** (decodifica singola e multipla, `%2F`, `\`, `;param`, `//`, `.`/`..`, `#`, punto finale). La richiesta passa solo se passa in **ogni** lettura. Byte NUL, più di 64 letture o path oltre 8 KiB ⇒ `400`/`414`, solo dove ci sono `paths`. | rifiutare ogni `%2F` romperebbe API legittime (GitLab); scegliere una sola lettura lascerebbe passare le altre |
| D7 | Rilettura ogni secondo; un file è applicato quando è rimasto identico per due letture. Attivo entro circa 2 s. | un editor che salva a pezzi non deve far applicare mezza regola |
| D8 | Modifica con errori ⇒ resta l'ultima versione valida. File **mai** stato valido ⇒ il componente è bloccato. Eccezione: se il file dichiara `mode: monitor` non blocca nulla, perché quella modalità lo promette. | mai una protezione finta, mai un'osservazione che spegne un sito |
| D9 | File vuoto ⇒ errore, con il suggerimento di cancellarlo o scrivere `allow: [any]`. | quasi sempre è un salvataggio a metà |
| D10 | Cambio di regole ⇒ le connessioni aperte non più ammesse vengono chiuse. Ogni connessione ammessa ascolta un `watch` di generazione e si rivaluta da sola. | approvata; nessun registro globale delle connessioni |
| D11 | IP del visitatore: quello del socket, oppure `X-Forwarded-For` **solo** se il socket è di un proxy in `trusted_proxies` (config vhost). Letto da destra, saltando i proxy fidati. Vale per tutte le superfici HTTP, richiesta per richiesta. | un proxy riusa la stessa connessione per visitatori diversi |
| D12 | Una porta con un file proprio non viene mai assegnata a caso. Resta assegnabile a chi la chiede, anche come `preferred_port`. | altrimenti il file proteggerebbe il tunnel sbagliato |
| D13 | `ports/` con `paths`: la porta accetta solo HTTP, con lo stesso `RequestGate` dei vhost, senza controllo di `Host` e senza toccare gli header. TLS non terminato da bore, o un altro protocollo ⇒ connessione chiusa. In `monitor` ciò che non è HTTP passa intatto ed è solo segnalato. | controllare solo la prima richiesta si aggira con keep-alive |
| D14 | `control.yml` blocca **prima** di leggere qualunque messaggio del client: si sa se è bore o SSH, non quale tunnel voleva. In `monitor` il tunnel si vede. | superficie minima verso un IP rifiutato |
| D15 | `secret`, `vpn`, `jump` controllano chi **entra** (consumer, `connect`, utente del jump). Chi espone passa solo da `control.yml`. | approvata |
| D16 | WAF: nomi e azioni di AWS. `block` su un set usa l'azione consigliata da AWS per ogni regola: quelle che AWS tiene in `count` restano in `count` finché non sono nominate una per una. | stesso comportamento di AWS |
| D17 | Modelli presi da OWASP CRS (Apache-2.0), livello di paranoia 1, più firme pubbliche per i CVE recenti. Generati da uno script e **versionati nel repository**; il CRS non viene mai scaricato a runtime. | riproducibilità e revisione umana della diff |
| D18 | **Mai `RegexSet`, mai Unicode nelle regex, cache DFA limitata.** Misurato: 8 KiB binari passano da 8,5 ms a 0,1 ms. | il WAF non deve diventare esso stesso il punto debole |
| D19 | Body: si guardano i primi 8 KiB. In `block` sono trattenuti finché non sono giudicati; dopo 500 ms senza nuovi byte quelli ricevuti passano, ma **l'ultimo pezzo solo dopo il giudizio**: il backend non ha mai una richiesta intera che il WAF rifiuta. In `count` nulla è trattenuto. Con `Expect: 100-continue` la testa passa subito: chi aspetta una parola dal backend la riceve. | un upload lento o in streaming non deve bloccarsi |
| D20 | Eventi aggregati per (IP, componente, richiesta, regola, esito). Tetti: 5.000 righe in memoria, 200 per IP, coda verso disco limitata. Oltre il tetto si perde dettaglio, mai i conteggi. | un attacco non deve riempire memoria o disco |
| D21 | `--firewall-log DIR` scrive `firewall.log` (JSON Lines, 5 file da 20 MB) e lo rilegge all'avvio. Path senza query; mai header di autorizzazione o contenuti. | storico dopo un riavvio, senza segreti |
| D22 | Dashboard e API in sola lettura. | un token admin rubato non può spegnere il firewall |
| D23 | Paesi: DB-IP Lite (CC BY 4.0, con attribuzione), incluso nell'immagine Docker e aggiornabile. | gratuito, senza account, ridistribuibile |
| D24 | Liste IP: IPsum (Unlicense) incluso. Spamhaus DROP **non** ridistribuito (i suoi termini non lo concedono): lo scarica il server dell'utente con `bore firewall update`. | rispetto delle licenze |
| D25 | Le tre regole di `ip-reputation` leggono `reputation/attackers.txt`, `scanners.txt` e `ddos.txt`, prima dalla cartella e poi da `--firewall-data`. Per la terza non esiste una lista pubblica equivalente e affidabile: funziona solo se l'amministratore fornisce il file. Nominare una regola senza la sua lista, o il set senza nessuna lista, è un errore. | meglio dirlo che simularla |
| D26 | `Host_localhost_HEADER` e `ApacheMod_HTTP2` non hanno codice: la prima non può accadere (il vhost è scelto dall'`Host`, un altro nome riceve `421`), la seconda riguarda HTTP/2, che i vhost non parlano. Compaiono come «coperta da bore». | niente codice irraggiungibile |
| D27 | Ban e rate limit sono per componente e per sorgente (IPv4, o /64 IPv6). Un ban si toglie con `except`, modificando il file o riavviando. | stessa unità di `--max-conns-per-ip` |
| D28 | Il limite si ricarica in modo uniforme (10 al minuto = uno ogni 6 secondi); ciò che è rifiutato non consuma. Risposta `429` con `Retry-After`; dove non c'è HTTP la connessione si chiude. | una sola data per sorgente, attesa calcolabile, nessun «gradino» a inizio finestra |
| D29 | Per il ban contano tutti i rifiuti (IP, path, limite, WAF) e le **password sbagliate**: token della dashboard, `--secret` dei client bore, password SSH. Non contano le chiavi SSH sconosciute (un client offre tutte quelle che ha) né le regole WAF in `count`. | è ciò che ci si aspetta da un fail2ban |
| D30 | Al massimo 100.000 sorgenti seguite per ogni file. Oltre, quelle note restano limitate e le nuove no. | un attacco distribuito non deve riempire la memoria |

## Architettura

```
src/firewall/
  mod.rs        Firewall: stato corrente, decisioni, agganci, revoca
  net.rs        IP, subnet, insiemi compilati, voci «private»
  geo.rs        DB dei paesi
  config.rs     file YAML -> struttura tipizzata, errori con riga
  policy.rs     struttura + liste + dati -> Policy compilata; decisione pura
  path.rs       letture di un path
  store.rs      cartella -> Ruleset, ricarica, stato dei file
  http.rs       guardia per connessione HTTP: IP reale, richieste, body
  limiter.rs    rate limit e ban
  events.rs     eventi aggregati, contatori, log su file
  update.rs     bore firewall update
  cli.rs        bore firewall check | rules
  waf/          catalogo delle 46 regole, decodifiche, motore, dati generati
```

La decisione è una **funzione pura** `(Policy, dati, richiesta) -> esito`. Server,
`bore firewall check` e la prova in dashboard chiamano la stessa funzione: ciò
che la prova dice è ciò che il server fa.

Agganci (tutti `Option`):

| Componente | Punto | Prima di |
|---|---|---|
| control (bore) | `Server::handle_connection` | mux e autenticazione |
| control (SSH) | prima di `SshGateway::serve_connection` | banner SSH |
| admin | `Server::serve_control_http_after_web` | `admin_http::serve` |
| webtransfer | `web_transfer_http::try_serve`, dopo la classificazione | qualunque risposta |
| fastlink | i tre punti che chiamano `FastLink::serve` | permesso `--max-conns` |
| vhost | i tre punti che chiamano `relay_vhost`, poi `RequestGate` | permesso `--max-conns` |
| porte | loop di accept nativo e SSH | permessi e apertura del canale |
| secret | `ConnectSecret` e `-L` SSH | registrazione del consumer |
| vpn | `ConnectVpn` | coppia o hub |
| jump | `open_ssh_jump_channel` | risposta al canale |

## Prestazioni (gate di release)

1. Firewall assente: banda e latenza entro il rumore rispetto alla 1.7.1.
2. Solo IP e paesi: nessuna perdita di banda.
3. WAF: tetto per richiesta, provato con contenuti costruiti per rallentarlo.

Rispettati il 2026-12-30, con i binari dell'immagine Docker; misure in `STATE.md`.

## Rischi

| Rischio | Contromisura |
|---|---|
| Falso positivo del WAF che ferma un sito | `count` consigliato per iniziare; eccezioni per regola e per path; prova a secco |
| Regola di path aggirata con codifiche | D6, con test per proprietà sulla chiusura delle trasformazioni |
| Costo CPU su input ostile | D18, corpus avversario nel gate |
| Amministratore che si chiude fuori | `control.yml` e `admin.yml` separati; `bore firewall check`; il file si corregge via SSH di sistema |
| Dati vecchi | età mostrata in dashboard; aggiornamento automatico; controllo di freschezza in release |
