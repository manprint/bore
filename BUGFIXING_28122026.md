# Bugfixing del 28/12/2026 — bore 1.6.0, 1.6.1, 1.6.2, 1.7.0 e 1.7.1

Esito di una revisione di sicurezza di bore 1.5.0, con attenzione al vhost: cosa è stato
corretto, cosa cambia per chi aggiorna, cosa resta da fare.

Il rapporto di analisi con le prove di riproduzione **non è nel repository** (il repo è
pubblico). Le voci ancora aperte sono quindi descritte solo quanto serve a pianificarle.

La sigla `Sn` è quella usata nell'analisi.

## Sintesi

| ID | Argomento | Stato |
|----|-----------|-------|
| S2 | Access log: chiave scelta dal visitatore | corretto |
| S3 | Connessioni non autenticate senza limite né scadenza | corretto (resta un limite, vedi sotto) |
| S5 | Basic auth aggirabile con request line "tolleranti" | corretto |
| S6 | Header iniettati aggirabili | corretto in parte |
| S8 | Testo in chiaro accettato sulla porta TLS con `--ssh-gateway` | corretto, opt-in |
| S13 | IP del chiamante perso sulla porta unificata | corretto |
| S15 | Access log incompleto | corretto |
| S16 | Il reload di `vhost.yml` perdeva gli override | corretto |
| —   | Header di risposta iniettati sul `100 Continue` | corretto |
| —   | Test instabile in `vhost_test` | corretto |
| S1 | Autenticazione del server/listener sul percorso QUIC diretto | **corretto in 1.6.1** |
| S4 | `--max-conns` unico per tutto il server | **corretto in 1.6.1**, opt-in |
| S6 | Header di **risposta** solo sulla prima risposta | **corretto in 1.6.1** (la richiesta resta solo la prima) |
| S7 | Prenotazioni basate su un `client_id` dichiarato | **corretto in 1.6.1**, opt-in |
| S14 | Un header iniettato sostituiva quello, magari più severo, dell'applicazione | **corretto in 1.6.2**, opt-in (`?Nome`) |
| S3, S4, S5, S6, S7, S15 | Casi rimasti scoperti nelle correzioni qui sopra | **corretti in 1.6.2** |
| —   | Certificato rinnovato ignorato dalla porta di controllo | **corretto in 1.6.2** |
| S6, S9 | Solo la prima richiesta di una connessione veniva controllata e riscritta | **corretto in 1.7.0** |
| S10 | Il visitatore sceglieva l'IP visto dall'applicazione | **corretto in 1.7.0** |
| —   | Un visitatore teneva occupata una connessione vhost per sempre | **corretto in 1.7.0** |
| —   | Un vhost di nome `port:<N>` entrava nel pool QUIC di un tunnel pubblico | **corretto in 1.7.0** |
| —   | `bore transfer listener` scriveva fuori dalla cartella di destinazione | **corretto in 1.7.0** |
| —   | `permit=` di una chiave SSH ignorato da `ssh -L` | **corretto in 1.7.1** |
| S11, S12, S17 | | aperti |

## Correzioni

### S2 — Access log
**Problema.** La chiave del file di log derivava dall'header `Host` grezzo: un visitatore
poteva far creare un numero illimitato di file e writer.
**Correzione.** La chiave è `<label registrata>.<base_domain>`, calcolata dentro
`relay_vhost` (`vhost::access_log_key`).
**Test.** `vhost_access_log_key_ignores_the_host_header_spelling`.

### S3 — Connessioni non identificate
**Problema.** Una connessione TCP che non diceva nulla restava aperta senza scadenza, e il
loro numero non aveva un limite.
**Correzione.**
- Il primo stream di controllo deve arrivare entro 10 s.
- Le connessioni non ancora identificate (porta di controllo e `--ssh-port`) sono limitate
  di numero (nuovo modulo `src/preauth.rs`). Al limite cade la **più vecchia**, mai la
  nuova: un'ondata di socket muti scarta se stessa e non chiude fuori i client legittimi.
- Escono dal conteggio all'autenticazione bore, a quella SSH o a testa HTTP completa: un
  tunnel autenticato o una richiesta instradata non vengono mai scartati.
- Nessun flag. Capacità = descrittori oltre `--max-conns + 256`, minimo 256, massimo
  `max(--max-conns, 1024)`.
- Gli scarti si contano in `conn_rejections`.

**Limite che resta.** Non c'è un tetto per IP: chi apre connessioni molto in fretta può
ancora far cadere handshake lenti.
**Test.** `tests/preauth_test.rs`, `preauth::tests`, `t_ssh_dmx10_*`.

### S5 — Basic auth
**Problema.** Il riconoscimento "è HTTP?" era più severo di quello di alcuni backend: certe
request line venivano inoltrate senza chiedere le credenziali.
**Correzione.** `basicauth::sniff` considera HTTP anche: spazi o righe vuote iniziali, i
separatori che accetta `str.split()` di Python, il CR singolo, e le righe che iniziano con
`SSH-` ma contengono `HTTP/`.
**Test.** `lenient_request_lines_without_credentials_are_rejected`.

### S6 — Header iniettati (parziale)
**Problema corretto.** Una testa di richiesta oltre 16 KiB veniva inoltrata senza
riscrittura, quindi con gli header del visitatore al posto di quelli configurati.
**Correzione.** Se la rotta inietta header di richiesta, il server risponde
`431 Request Header Fields Too Large` e non inoltra nulla. Le rotte senza header da
iniettare restano trasparenti.
**Cosa resta.** La riscrittura vale solo per la prima richiesta di ogni connessione: un
header iniettato **non è un controllo di sicurezza**. Ora è scritto in `README.md` e
`docs/vhost/VHOST.md`.
**Test.** `vhost_oversized_head_is_refused_when_headers_are_injected`.

### `100 Continue`
**Problema.** Con `Expect: 100-continue` gli header di risposta iniettati (HSTS e simili)
finivano sulla risposta intermedia e mancavano su quella finale.
**Correzione.** Le risposte `1xx` diverse da `101` passano intatte; l'iniezione aspetta la
risposta finale, anche se arriva nella stessa lettura.
**Test.** `vhost_injected_headers_skip_the_interim_response`.

### S8 — `--require-tls`
**Problema.** Con `--ssh-gateway` la porta di controllo TLS accettava anche HTTP e client
bore in chiaro.
**Correzione.** Nuovo flag `--require-tls` / `BORE_REQUIRE_TLS`: l'HTTP riceve un `308`
verso https, il resto viene chiuso, `ssh -R/-L` continua a funzionare. Senza TLS
configurato il server non parte.
**Spento di default**, per non rompere chi usa client in chiaro sulla porta TLS.
**Test.** `t_ssh_dmx9_*`, `require_tls_without_a_certificate_does_not_start`,
`server_require_tls_is_off_unless_asked`.

### S13 — IP del chiamante
**Problema.** Un vhost servito sulla porta di controllo registrava e inoltrava `0.0.0.0`.
**Correzione.** La porta unificata passa l'indirizzo reale (log, provider, fast link).
**Test.** `vhost_unified_port_logs_the_real_caller`.

### S15 — Access log completo
**Problema.** Con header di risposta configurati veniva registrata solo la prima richiesta
di ogni connessione, con 0 byte. Inoltre, anche senza header: un upload col corpo successivo
alla testa non veniva registrato; `100 Continue` risultava la risposta; `HEAD`, `204` e
`304` con `Content-Length` inghiottivano le risposte seguenti.
**Correzione.** Un solo tap (`weblog::HttpAccessTap`) per entrambi i percorsi vhost, con
framing corretto di `1xx`, `101`, `HEAD`, `204`, `304`.
**Test.** `tap_*` in `weblog`, `vhost_access_log_records_every_request_of_a_connection`.

### S16 — Reload di `vhost.yml`
**Problema.** Il reload rileggeva il solo file: `--vhost-mode`, certificato, porte e dominio
dati come flag o variabili d'ambiente andavano persi.
**Correzione.** `vhost::VhostOverrides`, applicata all'avvio e a ogni reload. Un reload senza
dominio base viene rifiutato.
**Test.** `vhost_reload_keeps_command_line_overrides`.

### Test instabile
`vhost_direct_path_view_flips_to_relay_and_counts_the_fallback` condivideva la porta QUIC con
un altro test: falliva 8 volte su 12 eseguendo tutta `vhost_test`. Ora ha una porta sua
(0 fallimenti su 25).

## 1.6.1

### Header di risposta su ogni risposta
Gli header configurati (`default_response_headers`, `response_headers`) arrivavano solo
sulla prima risposta di ogni connessione: con keep-alive il browser riceveva il resto senza
HSTS, `nosniff`, `X-Frame-Options`. Ora ogni risposta finale è riscritta (nuovo modulo
`src/http_inject.rs`): si toccano solo le teste, i corpi passano senza copie, e se il
framing non è certo il resto della connessione passa intatto. Il limite sulla testa di
risposta è ora 64 KiB.

### S4 — Tetti per tunnel e per indirizzo
`--max-conns-per-tunnel` e `--max-conns-per-ip` (IPv6 per `/64`), entrambi spenti per
default. Vhost: `503` / `429` prima di aprire il collegamento al provider; tunnel pubblici
(nativi e SSH): connessione chiusa.

### S7 — Chiave di prenotazione
`key:` in `vhost.yml` e `--reservation-key` / `BORE_RESERVATION_KEY` sul client: la label
si registra solo dimostrando la chiave. Nessun provider può più registrare l'hostname del
server stesso (`--bind-domain`). Per SSH non serve chiave: l'identità è già provata dal
login.

### S1 — Certificato fissato sul percorso diretto
Il lato che chiama riceve sul canale di controllo l'impronta del certificato QUIC di chi
ascolta e rifiuta ogni altro certificato (vhost, pubblico, SSH jump, segreto, VPN). La
protezione vale quanto il canale di controllo: serve `--to https://…`. Con un peer più
vecchio il comportamento è quello di prima.

### Altri difetti corretti
- `bore transfer link`: il progresso del download non veniva mai scritto nel log mentre i
  dati scorrevano senza pause.
- Gate netns in CI: ora blocca davvero (`pipefail`); `transfer_link_netns_test` parte e
  passa (aveva tre difetti propri), `vpn_netns_test` `T-PINMTU` non è più casuale.
- `cargo clippy --no-default-features --all-targets` pulito.

### Prestazioni
Misure in locale (16 core, 1.5.0 / 1.6.0 / 1.6.1 alternate, mediane di più giri).

- Senza header di risposta (vhost HTTP e tunnel pubblici): invariate tra le tre versioni.
- Configurazione da produzione (HTTPS sulla porta unificata, access log, header), richieste
  minuscole in keep-alive: 157k / 149k / 139k richieste/s. Il costo è quello delle due
  funzioni nuove, circa 2 µs di CPU per risposta ciascuna: registrare ogni richiesta
  (1.6.0) e mettere gli header su ogni risposta (1.6.1).
- Nuove connessioni TLS: 3400 / 3322 / 3460 al secondo. Download e upload da 32 MiB:
  invariati.
- Nuove connessioni con header, senza TLS: CPU del server per connessione da 117 a 64 µs
  (+16% richieste/s rispetto a 1.6.0), perché i buffer di inoltro partono da 16 KiB e
  crescono solo sui trasferimenti grandi.
- La riscrittura degli header costa circa 0,7 µs per richiesta e risposta di dimensioni
  realistiche (ricerca dei separatori con `memchr`).

### Verifiche
- `cargo fmt`, `clippy -D warnings` su tutte le combinazioni di feature.
- 1619 test, 0 falliti.
- Tutte le suite netns bloccanti della CI, in locale.

### Cosa cambia aggiornando da 1.6.0
- Protocollo compatibile nei due sensi: solo campi nuovi e facoltativi. Il controllo del
  certificato richiede server e client 1.6.1.
- Una label con `key:` accetta solo provider 1.6.1 (o SSH).
- Le rotte con header di risposta ora li ricevono su tutte le risposte: un
  `Cache-Control` o un `X-Frame-Options` che prima toccava solo la prima risposta ora vale
  per tutte.
- API della libreria: le funzioni di `holepunch` che chiamano un peer ricevono l'impronta
  attesa (`Option<CertPin>`).

## 1.6.2

La 1.6.1 è stata riverificata riproducendo ogni difetto. Le correzioni di S1, S2, S8, S13, S16 e
`100 Continue` hanno tenuto; le altre avevano casi scoperti.

### S7 — Una prenotazione con maiuscole perdeva la chiave
`subdomain: MyApp` con `key:` si registrava come `myapp` senza chiave: due ricerche della stessa
prenotazione usavano regole diverse. Ora la ricerca è una sola, senza distinzione di maiuscole.
Inoltre un errore di sintassi in `vhost.yml` stampava nel log le righe vicine, chiave compresa:
ora riporta solo riga e colonna.

### S5 — Basic auth
Restavano fuori i metodi con caratteri non ammessi (`GE(T`, `@`). Ora una prima riga che contiene
`HTTP/` è HTTP qualunque sia la prima parola. Su `bore vhost`, che trasporta solo HTTP, senza
credenziali non passa più **nulla**.

### S3 e S4 — Posti di `--max-conns`
- Chi chiedeva una pagina del server (admin, risorse web-transfer) senza mai leggerla usciva dal
  limite delle connessioni non identificate e restava per sempre. Ora ne esce solo chi si
  autentica, entra in una stanza o viene instradato, e le risposte del server scadono in 60 s.
- Sulle porte vhost dedicate un posto di `--max-conns` si occupava all'arrivo: poche connessioni
  mute bloccavano ogni tunnel, anche con `--max-conns-per-ip`. Ora si occupa dopo
  l'instradamento (vhost, fast link) o l'autenticazione (`--ssh-port`), e anche quelle porte
  scartano la connessione muta più vecchia. Al limite un vhost risponde `503`.

### S6 — Header di richiesta iniettati
Nella prima richiesta la copia del visitatore passava se scritta con `_` al posto di `-` o dopo un
CR isolato dentro un'altra riga. Ora viene tolta in ogni grafia.

### S15 — Access log
Una richiesta poteva non comparire nel log pur essendo servita: più di 64 header, un header
malformato, uno spazio iniziale. Con `--basic-auth` il log del provider restava vuoto. Le
risposte senza `Content-Length` segnavano 0 byte. Ora ogni richiesta inoltrata ha la sua riga;
una rimasta senza risposta ha stato `499`. I caratteri di controllo sono sempre codificati.

### S14 — Header di default che non sostituiscono
Un nome con `?` davanti (`"?Content-Security-Policy"`) viene aggiunto solo se l'applicazione non
manda quell'header. Senza `?` il comportamento resta la sostituzione. `README.md` riporta un
insieme pronto di header di sicurezza.

### Regressione della 1.6.1: risposte con LF semplice
Dalla seconda risposta di una connessione, una testa con righe terminate da solo `LF` restava
bloccata. Il framing HTTP è ora in un modulo solo (`src/http_framing.rs`), usato da iniezione e
log, e accetta entrambe le forme.

### Certificato della porta di controllo
`--cert-file` / `--key-file` si rileggono quando cambiano, senza riavvio, su porta di controllo,
tunnel `--https` e SSH su TLS. Una coppia non valida lascia in uso il certificato precedente.

### Altro
- Le pagine del server (admin, 404) hanno `Content-Security-Policy`, `Referrer-Policy`,
  `Permissions-Policy`, `nosniff` e `X-Frame-Options`.
- Il gateway SSH propone solo i metodi configurati: senza file delle password non chiede più una
  password che nessuno può indovinare.
- `--no-default-features --features ssh-gateway` ora compila.

### Cosa cambia aggiornando da 1.6.1
- Protocollo invariato: client e server si aggiornano in qualsiasi ordine.
- `--basic-auth` su `bore vhost` rifiuta anche il traffico non HTTP. Su un tunnel TCP pubblico
  una riga di testo non terminata viene trattenuta fino a 3 s e poi chiusa.
- L'access log ha righe in più (richieste malformate, `499`).
- Sulle porte vhost dedicate l'eccesso di connessioni riceve `503` invece di una chiusura.

### Prestazioni
1.6.1 e 1.6.2 alternate tre volte in locale, HTTPS sulla porta unificata con access log e header:
keep-alive 111k / 113k richieste/s (mediane) con circa il 6% di CPU in meno nel server; nuove
connessioni TLS 6845 / 6637 al secondo, dentro la variazione tra un giro e l'altro; download da
32 MiB invariati.

### Verifiche
- `cargo fmt`, `clippy -D warnings` su sei combinazioni di feature; 1635 test, 0 falliti.
- Tutte le suite netns bloccanti della CI, più NAT/UDP, in locale: 0 falliti. Le due suite VPN
  eseguite di seguito sulla stessa macchina si disturbavano (marker lasciato in `/run` da un
  processo ucciso, inode di namespace riciclato): corretto negli script.
- E2e web su Chromium, Firefox e WebKit.
- Le prove di riproduzione, rosse su 1.6.1, sono verdi su 1.6.2.
- **macOS non verificato**: per 1.6.0 e 1.6.1 i job in CI sono stati annullati.

## 1.7.0

### S6 e S9 — Ogni richiesta di una connessione vhost
**Problema.** Dopo la prima richiesta la connessione diventava un tubo: le successive arrivavano
all'applicazione con qualunque `Host` o con un URL assoluto, e senza gli header configurati.
Un'applicazione che costruisce i link da `Host` rispondeva `Location: http://evil.example/...`.
**Correzione.** Un solo percorso per tutti i vhost, TCP e QUIC (`src/http_requests.rs`), che legge
ogni richiesta: altro sito `421`, messaggio ambiguo `400`, testa oltre 64 KiB `431`. Una richiesta
rifiutata non raggiunge l'applicazione.

### S10 — IP del visitatore
**Problema.** `X-Forwarded-For` del visitatore passava intatto e l'IP vero non veniva comunicato:
bastava cambiarlo a ogni tentativo per aggirare un limite sui login falliti.
**Correzione.** `Forwarded`, `X-Real-IP` e `X-Forwarded-*` del visitatore vengono tolti e bore
scrive i valori veri. Un proxy davanti a bore va elencato in `trusted_proxies`.

### Connessioni tenute per sempre
**Problema.** Chi non chiudeva dopo `Connection: close`, o non leggeva la risposta, occupava un posto
di `--max-conns*` senza scadenza: pochi indirizzi bastavano per bloccare un sito.
**Correzione.** 5 minuti quando tocca solo al visitatore, 10 s quando l'applicazione ha chiuso.
Risposte lente, flussi di eventi e WebSocket non hanno scadenza.
**Limite.** Si può ancora riaprire: quanti posti prende un indirizzo lo decide
`--max-conns-per-ip`.

### Percorsi UDP
- **vhost `--udp`**: usa lo stesso percorso, quindi le stesse correzioni.
- **Label.** L'endpoint QUIC distingue i tunnel per nome (`port:<N>` per i pubblici) e la label
  vhost non era validata: un client registrato come `port:51377` riceveva parte dei visitatori
  del tunnel pubblico su quella porta. Serviva il `--secret` del server. Ora la label deve essere
  un nome DNS.
- **Proxy pubblico con porta**: trasporta byte qualsiasi (SSH, database), quindi i controlli HTTP
  non si applicano e una scadenza chiuderebbe sessioni legittime. Nessuna modifica: valgono
  `--max-conns-per-ip` e `--max-conns-per-tunnel`.

### `bore transfer listener` — Scritture fuori dalla destinazione
**Problema.** Il ricevente si fidava di ciò che dichiarava il mittente:
- il nome del trasferimento poteva essere un percorso (`../x`, `/x`), e il file finiva lì;
- il `transfer_id` entrava nel percorso della cartella temporanea;
- con più sorgenti, una radice dichiarata come link simbolico faceva **spostare** nella
  destinazione file del ricevente;
- il bit setuid veniva applicato ai trasferimenti da stdin.

**Correzione.** Il nome deve essere un solo componente, il `transfer_id` non diventa mai un
percorso, la radice multi-sorgente deve essere una cartella, i link si creano per ultimi, setuid e
setgid non si applicano. Corretto anche un difetto senza malizia: un file di nome `state.json`
veniva scritto sopra lo stato di ripresa.

### Cosa cambia aggiornando da 1.6.2
- Protocollo invariato. Per i vhost basta aggiornare il server; per `bore transfer` va aggiornata
  la macchina che **riceve**.
- **Con un proxy davanti a bore, `trusted_proxies` è necessario**: altrimenti l'applicazione vede
  l'indirizzo del proxy.
- L'applicazione riceve `X-Forwarded-For`, `-Proto`, `-Host` e `X-Real-IP`
  (`forwarded_headers: false` per non riceverli).
- Header di richiesta configurati: ora su ogni richiesta.
- Label con maiuscole, punti o altri caratteri: errore chiaro. Prima si registravano, ma nessun
  visitatore poteva raggiungerle.

### Prestazioni
1.6.2 e 1.7.0 alternate tre volte in locale: nuove connessioni TLS e download da 32 MiB alla pari
entro la variazione tra i giri; keep-alive con risposte minime 114k / 108k richieste/s (mediane), con
circa il 15% di CPU in più per richiesta (3-4 µs): è il costo di leggerle tutte.

## 1.7.1

### `permit=` ignorato da `ssh -L`
**Problema.** Il gateway SSH applicava `permit=` a chi pubblica (`-R`), non a chi si collega a un
tunnel segreto (`-L`): una chiave limitata a una porta pubblica raggiungeva qualunque tunnel
segreto di cui conoscesse il nome.
**Correzione.** Lo stesso controllo vale per `-L`, prima di cercare il tunnel: il rifiuto non dice
se il nome esiste. Gli SSH jump host restano fuori da `permit=` per scelta, ora scritto nel README.
**Test.** `t_ssh_sec4_permit_limits_secret_consumers`.

**Cosa cambia.** Una chiave con `permit=` ma senza una voce `secret/...` non può più usare `-L`
verso i tunnel segreti: chi lo fa deve aggiungerla. Le chiavi senza `permit=` non cambiano. Basta
aggiornare il server.

## Cosa cambia aggiornando da 1.5.0

- Il server porta il limite soft dei file descriptor a `--max-conns + 512` (era `+ 256`).
  Chi fissa `ulimit`/`nofile` al vecchio valore vede un avviso all'avvio.
- Una connessione che non apre lo stream di controllo entro 10 s viene chiusa.
- L'access log ha **più righe**: ogni richiesta, non solo la prima. Controllare rotazione e
  spazio disco.
- Con `--basic-auth` alcune forme insolite di request line ora ricevono `401`.
- Su una rotta con header di richiesta iniettati, una testa oltre 16 KiB riceve `431`.
- `--require-tls` è nuovo e spento: nessun cambiamento se non lo si imposta.
- Protocollo invariato: client e server 1.5.0 e 1.6.0 sono intercambiabili.
- API della libreria: `Server::set_vhost_config_path` riceve anche gli override;
  `vhost::relay_vhost` richiede uno stream `Send`.

## Verifiche eseguite

- `cargo fmt`, `cargo clippy --all-features --all-targets -- -D warnings`.
- 1591 test, 0 falliti.
- Suite netns locali: vhost (16/0), vhost hard (6/0), admin dashboard (31/0),
  local/proxy (16/0).
- `vhost_test` + `preauth_test` ripetuti 15 volte senza fallimenti.
- Ogni correzione ha un test visto fallire prima della correzione.

## Da fare

### Codice

| ID | Cosa | Direzione | Impegno |
|----|------|-----------|---------|
| S11 | Nessun avviso se il server parte senza `--secret` | `warn!` all'avvio | minimo |
| S12 | Nessun avviso se il client usa `--to` senza `https://` | `warn!` all'avvio | minimo |
| S17 | Senza `--ssh-gateway` le preconnessioni dei browser ricevono byte non HTTP | non avviare il mux prima del primo byte del peer | piccolo |

### Note minori

- `edge.rs` e `vhost.rs` estraggono `Host` con due parser diversi.
- Nessun rate limit sul token admin.
- Tenant sullo stesso dominio base sono "same-site": meglio un dominio registrabile
  separato per i tenant.
- Una testa di **risposta** oltre 64 KiB viene inoltrata senza gli header iniettati.
- Con `--ssh-gateway` e senza `--require-tls`, il testo in chiaro resta accettato sulla
  porta TLS.
