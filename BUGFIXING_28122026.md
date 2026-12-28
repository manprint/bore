# Bugfixing del 28/12/2026 — bore 1.6.0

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
| S1, S4, S7, S9, S10, S11, S12, S17 | | aperti |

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
| S1 | Rafforzare l'autenticazione del server sul percorso QUIC diretto (`--udp`) | legare il canale QUIC alla sessione TLS di controllo (TLS exporter); cambia il protocollo | medio-grande |
| S4 | `--max-conns` è unico per tutto il server | quota per tunnel/vhost, da progettare | medio |
| S6 | Riscrivere gli header su **ogni** richiesta, non solo la prima; trattare le varianti con `_` | parsing HTTP/1.1 per richiesta, oppure `Connection: close` sulle rotte con iniezione | grande |
| S7 | Le prenotazioni si basano su un `client_id` dichiarato dal client | credenziale per prenotazione, da progettare | grande |
| S9 | Instradamento deciso per connessione, non per richiesta | stesso lavoro di S6 | grande |
| S10 | Gestione degli `X-Forwarded-*` in ingresso | rimuoverli o riscriverli | medio |
| S11 | Nessun avviso se il server parte senza `--secret` | `warn!` all'avvio | minimo |
| S12 | Nessun avviso se il client usa `--to` senza `https://` | `warn!` all'avvio | minimo |
| S17 | Senza `--ssh-gateway` le preconnessioni dei browser ricevono byte non HTTP | non avviare il mux prima del primo byte del peer | piccolo |

### CI (preesistenti, trovati durante il rilascio)

1. **Il gate netns non blocca.** In `.github/workflows/e2e_netns.yml` lo step
   `sudo … | tee log` non ha `shell: bash`, quindi manca `pipefail` e il codice di uscita
   dello script va perso. Nella release 1.5.0 `vpn_netns_test` aveva `FAIL=1` ed è risultata
   verde. Correzione: aggiungere `shell: bash` allo step; prima sistemare i punti 2 e 3,
   altrimenti il rilascio si blocca.
2. **`transfer_link_netns_test` non parte in CI** (`missing prerequisite: cargo`).
3. **`vpn_netns_test`, caso `T-PINMTU/pinned`**, falliva già sulla 1.5.0.
4. `cargo clippy --no-default-features --all-targets` fallisce in `holepunch.rs`.

Finché il punto 1 è aperto, l'esito delle suite netns va letto nei riepiloghi dei log.

### Note minori

- `edge.rs` e `vhost.rs` estraggono `Host` con due parser diversi.
- Nessun rate limit sul token admin.
- La label vhost registrata non è validata dal server.
- Tenant sullo stesso dominio base sono "same-site": meglio un dominio registrabile
  separato per i tenant.
- Una testa di **risposta** oltre 16 KiB viene inoltrata senza gli header iniettati.
- Con `--ssh-gateway` e senza `--require-tls`, il testo in chiaro resta accettato sulla
  porta TLS.
