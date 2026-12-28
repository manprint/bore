# SSH Access Gateway per bore

> **Stato**: **implementato** (feature `ssh-gateway`, branch `ssh`). §§0-5 restano il documento
> di analisi originale (record di design); §6 è la guida operativa, scritta dopo
> l'implementazione e verificata comando per comando contro un server locale reale.
> **Data analisi**: 2026-07-03 · **Data implementazione**: 2026-07-04
> **Scopo**: valutare un gateway SSH di ingresso per creare tunnel **public**, **secret** e
> **vhost** usando un normale client `ssh`/`autossh`, senza binario `bore` sul lato client.
>
> **Estensione SSH jump host (finalizzata 2026-08-08, fasi 1–5):** il gateway supporta provider
> `-R jump/<alias>:<porta>:host:<porta>` e destinazioni ProxyJump sotto
> `--ssh-jump-base-domain`. Solo queste nuove operazioni applicano il binding classico
> username-credenziale; public/vhost/secret conservano il comportamento documentato qui.
> Il provider bore nativo può usare il QUIC server-direct condiviso con fallback TCP caldo;
> il provider OpenSSH resta TCP-only.

---

## 0. Sintesi esecutiva

**Verdetto: fattibile**, con un'architettura precisa: un server SSH **embedded nel processo
`bore server`** (crate `russh`, feature-gated) che fa **solo da ingress**: interpreta le
richieste SSH standard (`tcpip-forward` per `-R`, `direct-tcpip` per `-L`) e le mappa sul
data path server-side **già esistente** (registry vhost, registry secret, bind delle porte
pubbliche, admin, weblog, `--max-conns`). Nessuna modifica al protocollo wire bore: il
gateway è puramente additivo.

Punti fermi:

| Domanda | Risposta breve |
|---|---|
| 1. Fattibile? | **Sì.** SSH sostituisce il tratto client↔server (canali SSH al posto dei substream yamux). Tutto il resto si riusa. |
| 2. Perdiamo funzionalità? | Sul tratto SSH: **sì** — niente QUIC, niente `--carriers>1`, niente hole-punch, niente `bore transfer`. Eccezione jump: un provider nativo `bore sshjhost --udp` può usare QUIC sul solo tratto server→target. Dettaglio in §2.2/§6.15. |
| 3. Tutto su 443? | **Sì.** Demux a byte-peek su TCP 443 (SSH / TLS / HTTP / yamux) + QUIC su UDP 443. §2.3. |
| 4. UDP? | **No sul tratto OpenSSH** — il protocollo SSH è TCP-only. Per jump con provider bore nativo, server→provider può usare QUIC diretto sullo stesso UDP 443, con TCP caldo come fallback. §2.4/§6.15. |
| 5. Parametri via SSH? | Sì, 3 canali: stringa comando `exec`, variabili `SetEnv/SendEnv`, opzioni per-chiave nel file authorized_keys. Tabella completa flag→meccanismo in §3. |
| 6/11. Stabilità? | Sì: keepalive SSH bidirezionale (client `ServerAlive*`, server keepalive interno 1 s + reaper 15 s, stesso deadline dei client nativi) + `autossh`/systemd + policy di takeover alla riconnessione. §2.6/§2.11. |
| 7. Comandi d'esempio coerenti? | **Due su quattro sono sintatticamente invalidi** per OpenSSH; correzioni in §2.7. |
| 8. Parametri SSH client? | Sì, tutti — sono lato client, il gateway deve solo rispondere ai keepalive. §2.8. |
| 9/10. Auth chiavi + password con hot-reload? | Sì per entrambe; il reload è "by construction" (lettura a ogni tentativo di auth). §2.9/§2.10. |

**Trade-off centrale (banda/latenza/stabilità)**: il tratto SSH è **una** connessione TCP con
finestre per-canale (~2 MiB su OpenSSH) e HOL-blocking tra canali. Per throughput massimo e
path diretto UDP il client bore nativo resta superiore. Il gateway SSH vale come **ingresso
universale a zero installazione** (qualunque macchina con `ssh`, incluse Windows/macOS/router),
non come sostituto del client nativo. I due mondi convivono sulla stessa porta.

**Prior art** che dimostra la fattibilità del modello: [sish](https://github.com/antoniomika/sish),
serveo.net, localhost.run, tuns.sh — tutti fanno esattamente "ssh -R come ingress di un tunnel
HTTP/TCP". Nessuno di questi però offre l'equivalente dei tunnel secret bore né la convivenza
con un data path QUIC nativo: è il valore aggiunto di questa proposta.

---

## 1. Architettura proposta

### 1.1 Vista d'insieme

```
                      TCP 443 (un solo socket)
                            │  peek 1° byte (timeout 2s)
        ┌───────────────────┼──────────────────────┬───────────────┐
        │ "SSH-"            │ 0x16 (TLS)           │ verbo HTTP    │ 0x00 (yamux)
        ▼                   ▼                      ▼               ▼
  ┌──────────┐      TLS accept (cert esistente)  vhost HTTP     bore control
  │ SSH  GW  │        │ peek di nuovo:           plain          plain (no TLS)
  │ (russh)  │        ├─ HTTP → vhost/admin
  │          │        ├─ yamux → bore control (path attuale)
  │ auth:    │        └─ "SSH-" → SSH-over-TLS (in v1, D-SSH4)
  │ · pubkey │
  │ · passwd │       UDP 443: endpoint QUIC esistente (vhost + public --udp, invariato)
  └────┬─────┘       UDP 7835: STUN responder (invariato)
       │  richieste SSH → mapping:
       │   tcpip-forward("", 9005)              → tunnel PUBLIC porta 9005
       │   tcpip-forward("mysub", 80)           → tunnel VHOST "mysub"
       │   tcpip-forward("tcp-secret-id", 0)    → SECRET provider "tcp-secret-id"
       │   direct-tcpip → ("tcp-secret-id", 0)  → SECRET consumer (per-connessione)
       ▼
  data path server ESISTENTE (registry, relay, admin, weblog, max-conns)
       │  al posto del substream yamux verso il client:
       └─ canale SSH `forwarded-tcpip` (per -R) / `direct-tcpip` (per -L)
```

### 1.2 Il punto di innesto: astrazione del "link verso il client"

Oggi il lato server parla col client attraverso `mux::Opener/Acceptor/Stream`
(`mux.rs:23` — `Stream = Compat<yamux::Stream>`); tutta la logica di relay/splice opera
già su `AsyncRead + AsyncWrite` generici (`copy_bidirectional_with_sizes`). L'innesto
richiede **una** astrazione nuova:

```
trait ClientLink {                      // nome indicativo
    async fn open_substream(&self) -> io::Result<Box<dyn Duplex>>;
}
impl per CarrierPool (yamux)  → path attuale, byte-identico, scrive STREAM_READY
impl per SshForward (russh)   → apre canale `forwarded-tcpip`; NON scrive STREAM_READY
```

Dettaglio critico: `mux::STREAM_READY` è protocollo bore-client (scritto dal server prima
dello splice, es. `secret.rs:735`, `vhost.rs relay_vhost`). Un client SSH **non lo capisce**:
il marker deve restare **dentro** l'implementazione yamux del link, mai sul canale SSH
(altrimenti 1 byte spurio — `mux.rs:35`, `STREAM_READY: u8 = 0` — in testa a ogni
connessione proxata). Questo è il refactoring più
delicato dell'intera feature — piccolo ma trasversale (`serve_tunnel`, `secret::relay`,
`vhost::relay_vhost`).

Punti di innesto concreti già individuati:
- accept/demux: `server.rs:983-1008` (accept loop) + `route_connection` `server.rs:1055-1085`
  (il byte-peek HTTP-vs-bore esiste già, con `Prefixed` in `prefixed.rs` per il replay del
  byte letto — si estende con i rami SSH e TLS);
- public: bind con `create_listener` (`server.rs:1011`), pattern accept-loop di `serve_tunnel`;
- vhost: registrazione in `VhostRegistry` (`vhost.rs:576`), routing Host già server-side
  (`vhost.rs:160,1168,1236`) → funziona identico per provider SSH;
- secret: `secret::serve_provider` (`secret.rs:254`) / `serve_consumer` (`secret.rs:441`) /
  `relay()` con failover (`secret.rs:688-743`);
- admin: `admin::register()` + `Entry` (nuovo campo `transport: ssh|bore`).

### 1.3 Componenti nuovi

| Componente | Contenuto |
|---|---|
| `src/sshgw.rs` (nuovo) | Server SSH russh: handshake, auth (chiavi/password), parsing `tcpip-forward`/`direct-tcpip`/`exec`/`env`, keepalive/reaper, mapping → registry bore |
| Auth store | Lettura authorized-keys-dir + passwords-file a ogni tentativo (hot reload), cache per mtime |
| Flag server | `--ssh-gateway`, `--ssh-host-key-file`, `--ssh-authorized-keys-dir`, `--ssh-passwords-file`, (opz.) `--ssh-banner`, (opz.) `--ssh-advertise-address`/`--ssh-advertise-port`, (opz.) `--ssh-window-size` |
| Feature Cargo | `ssh-gateway` (russh + argon2 fuori dal binario di default) |

**Invariante nuovo proposto (I-SSH1, sul modello di I-MC1/DEC-M1)**: `--ssh-gateway` assente
⇒ accept path e data path **byte-identici** a oggi. Il demux esteso si attiva solo col flag.

Nota `#![forbid(unsafe_code)]`: vale per il crate bore, non per le dipendenze — `russh` si
integra come qualunque altra dipendenza (stesso ragionamento di quinn/ring); nessun pattern
"crate ponte" alla `bore-android-tun` necessario, salvo sorprese in audit.

### 1.4 Alternativa scartata: OpenSSH sshd + ForceCommand

Usare un vero `sshd` davanti a bore (ForceCommand/`permitlisten` + helper) è stato valutato e
scartato: sshd **binda lui stesso** i remote forward (nessuna integrazione con registry/admin/
vhost bore), niente semantica "nome = subdomain/secret-id" senza patch, niente password multiple
con hot-reload, un demone esterno in più da orchestrare nel container, niente demux sulla 443
condivisa. L'SSH embedded è più codice nostro ma è l'unico modo di avere l'integrazione vera.

---

## 2. Risposte ai 12 punti

### 2.1 Fattibilità (banda massima / latenza minima / stabilità massima)

**Fattibile.** SSH fa solo da ingress: dal gateway in poi (bind porte pubbliche, routing
Host vhost, relay secret con failover carrier, contatori admin, weblog) si riusa il codice
esistente. Il tratto sostituito è **solo** client↔server: canali SSH multiplexati su una
connessione TCP al posto dei substream yamux (concettualmente identici: entrambi stream
multiplexati con flow-control per-stream su una TCP).

Valutazione onesta sui tre assi:

| Asse | Tratto SSH | Note |
|---|---|---|
| **Banda** | Buona, vicina al nativo per singola connessione | 1 sola conn TCP (niente `--carriers`). La banda per-connessione è limitata dalla finestra di flow-control del canale SSH ≈ finestra/RTT. Il gateway alza la finestra lato server dai 2 MiB di default di russh a **16 MiB** (`--ssh-window-size`, `BORE_SSH_WINDOW_SIZE`) ⇒ ≈160 MB/s @100 ms per la direzione **server-riceve** (risposte del servizio locale → download del visitatore, il caso web dominante); la direzione opposta (upload verso il servizio) resta governata dalla finestra del **client OpenSSH**. Crypto AES-GCM/chacha20 a line-rate su CPU moderne (multi-Gbps/core, non è il collo) |
| **Latenza** | Invariata | Nessun hop in più: il canale SSH termina nello stesso processo server; +1 framing trascurabile |
| **Stabilità** | Equivalente al nativo | Con la ricetta §2.6: keepalive interno + `ServerAlive*` + autossh/systemd + takeover. La riconnessione è "ricrea tunnel" esattamente come `--auto-reconnect` |

Limiti strutturali del tratto SSH (non aggirabili):
- **HOL-blocking**: un pacchetto perso sulla TCP unica stalla *tutti* i canali (è il problema
  che `--carriers` risolve per il client nativo);
- **cwnd condivisa**: tutte le connessioni proxate condividono una congestion window;
- niente QUIC/UDP direct (→ §2.4).

**Tuning finestra (`--ssh-window-size`, `BORE_SSH_WINDOW_SIZE`, byte, default 16 MiB):**
è la finestra di ricezione per-canale annunciata dal server. Ogni connessione proxata è un
canale SSH e il throughput della direzione *server-riceve* (client→server: le risposte del
servizio locale, cioè i download) è limitato a ≈ finestra/RTT finché non arrivano i
`WINDOW_ADJUST`. Alzarla migliora il throughput di singola connessione su link ad alto BDP
(alta latenza), al costo di memoria per connessione attiva (è un tetto di credito, non una
preallocazione: un tunnel idle o LAN non bufferizza nulla). Valori sotto una dimensione di
pacchetto vengono clampati verso l'alto con un warning. La finestra della direzione opposta
(upload verso il servizio locale) è governata dal client OpenSSH e non è configurabile lato
server. `maximum_packet_size` resta il default SSH (32 KiB, negoziato al minimo tra i due peer).

Conclusione: per "banda massima" il client bore nativo resta lo strumento; l'SSH gateway è la
porta d'ingresso universale. Sono complementari, non alternativi.

### 2.2 Funzionalità perse (solo per i tunnel originati via SSH)

| Funzionalità | Via SSH | Perché / mitigazione |
|---|---|---|
| `--udp` / QUIC direct (public, vhost, secret) | ❌ | SSH è TCP-only (§2.4). Per `sshjhost`, solo un provider bore nativo può accelerare server→provider (§6.15) |
| `--carriers > 1` | ❌ | Una sola connessione SSH. I canali danno già multiplexing, ma senza isolamento cwnd/HOL |
| Hole-punch (`--stun-server`, `--upnp`, `--try-port-prediction`, `--nat-udp-*`) | ❌ | Ha senso solo col path UDP |
| `bore transfer` (resume, BLAKE3, `--parallel`) | ❌ | Protocollo applicativo del client bore. Via SSH si usa il normale `scp`/`rsync`… che però non passa dal tunnel bore |
| `--https`/`--force-https` | ✅ (public) / n/a (vhost) | Per i tunnel **public**: parametri `https=`/`force-https=` — il gateway termina TLS server-side sulla porta pubblica (`edge::accept`, stesso codice del client nativo). Per **vhost**: nessun parametro, HTTPS è già governato server-side da `vhost.yml`/`--vhost-mode` |
| `--basic-auth` | ⚠️ diverso | In bore la enforce il *provider*; via SSH deve farla il **gateway** (401 server-side). Fattibile per vhost/public HTTP perché l'head HTTP è già parsato server-side; per secret/TCP generico non applicabile |
| `--auto-reconnect` | ✅ equivalente | Lo fa `autossh`/systemd invece del client |
| Consumer secret con path diretto p2p | ❌ | Il direct QUIC p2p richiede il client bore su *entrambi* i lati. Provider nativo + consumer SSH = sempre relay |
| Compressione | ➕ bonus | `ssh -C` (zlib) — il client bore non ce l'ha |
| Weblog / admin / `--max-conns` / notes | ✅ | Tutto server-side, si riusa (weblog vhost già server-side) |

Cose che si **guadagnano**: zero-install (qualunque OS con OpenSSH ≥ 7.8, incluse Windows 10+,
router, NAS), auth per-identità con chiavi (oggi bore ha un solo `--secret` condiviso HMAC),
opzioni/restrizioni per-chiave, N tunnel su una sola sessione SSH (più `-R`/`-L` insieme).

### 2.3 Tutto sulla 443: sì

Oggi il compose mappa già `443:7835` (topologia "unified": il control port fa anche da
frontend vhost HTTPS, con routing per Host header — `server.rs:707-714`). Il demux esistente
è un byte-peek HTTP-vs-bore (`route_connection`, `admin_http::is_http_first_byte`). I primi
byte dei quattro protocolli sono **disgiunti**:

| Protocollo | Primo byte | Chi parla per primo |
|---|---|---|
| SSH | `S` (0x53, banner `SSH-2.0-…`) | entrambi (OpenSSH manda subito) |
| TLS | 0x16 (ClientHello) | client |
| HTTP plain | `G/P/H/D/O/T/C` | client |
| bore plain (yamux) | 0x00 | client (Hello immediato, yamux lazy) |

Modifica: spostare il peek **prima** dell'eventuale `TlsAcceptor::accept` (oggi il TLS accept
avviene subito, `server.rs:992` — un client SSH non parla TLS e farebbe fallire l'handshake).
Nuovo ordine: `accept → peek(1 byte, timeout 2 s) → dispatch`; il byte peekato si replay-a col
wrapper `Prefixed` già esistente.

Tre accortezze:
1. **Client SSH che aspettano il banner del server** (alcuni client storici, PuTTY in certi
   casi): non mandano nulla finché il server non si presenta. Soluzione standard (è quella di
   `sslh`): **timeout sul peek ⇒ assume SSH** e manda il banner. Sicuro **sul piano plain-TCP**:
   TLS/HTTP/bore parlano tutti per primi entro millisecondi.
2. **SSH-over-TLS** (DECISO: in v1 — D-SSH4): dopo il TLS accept si ri-peeka e si accetta
   `SSH-` anche *dentro* TLS → il tunnel passa i firewall/DPI che vogliono vero TLS sulla 443.
   Lato client: `ProxyCommand openssl s_client -quiet -connect %h:443` (o `stunnel`/`socat`).
   Costo marginale visto il demux a strati; il secondo peek riusa lo stesso `Prefixed`.
3. **Dentro TLS il "silenzio ⇒ SSH" da solo è SBAGLIATO per i browser** (bug reale trovato sul
   campo): le connessioni speculative/di pool di un browser (preconnect, socket extra per gli
   asset) completano l'handshake TLS e poi restano MUTE ben oltre i 2 s prima della prima
   request — il fallback le consegnava a russh, il banner `SSH-2.0-russh_…` compariva nella
   pagina e i socket avvelenati restavano nel pool del browser (request `pending`, asset
   mancanti anche dopo refresh). Fix: il demux post-TLS classifica **prima l'offerta ALPN del
   ClientHello** (`accept_tls_with_alpn` + `demux_classify_alpn`, `src/sshgw.rs`): ALPN
   presente e ≠ `ssh` (browser: `h2`/`http/1.1`; client bore nativo: `bore`) ⇒ MAI SSH, si va
   dritti al routing HTTP con pazienza da web server (`route_connection_known_http`, 60 s per
   la prima request, timeout ⇒ chiusura pulita, mai il path bore); ALPN letteralmente `ssh`
   (`openssl s_client -alpn ssh`) ⇒ gateway SSH immediato, senza attesa; NESSUN ALPN (stock
   `openssl s_client`) ⇒ resta il peek-silenzio di prima (D4 invariato). Il client bore nativo
   offre ALPN `bore` (`transport.rs::client_config`) — wire-compatibile: un server rustls senza
   `alpn_protocols` configurati ignora l'offerta. Regression: T-SSH-DMX3 (preconnect idle >2s
   con ALPN http ⇒ risposta HTTP, mai banner) e T-SSH-DMX4 (`-alpn ssh` ⇒ banner).
4. **`--require-tls` (opt-in).** Il demux pre-TLS accetta in chiaro HTTP e bore anche su una
   porta con certificato (braccio `PreTlsRoute::Direct`, default invariato: T-SSH-DMX1). Col
   flag quel braccio non serve nulla: HTTP ⇒ `308` verso `https://`, bore ⇒ chiusura (il
   client segnala lo schema `--to` sbagliato). SSH è classificato prima e non cambia.
   Regressione: T-SSH-DMX9.

Lato UDP niente da fare: l'endpoint QUIC (`vhost_quic_port`, default già 443) e lo STUN su
7835/udp restano invariati. **Risultato: TCP 443 = SSH + TLS(control/vhost/admin) + HTTP + bore
plain; UDP 443 = QUIC.** La 7835 può restare per retro-compatibilità o sparire dal mapping.

Zero-regression: il nuovo demux si attiva solo con `--ssh-gateway` (I-SSH1); senza flag il
path attuale resta byte-identico.

### 2.4 UDP: no sul tratto SSH (limite di protocollo), sì nel resto del sistema

Il protocollo SSH (RFC 4254) non ha forwarding UDP. Opzioni esaminate:

| Opzione | Verdetto |
|---|---|
| Canali SSH standard | Solo stream TCP-like. UDP impossibile |
| `ssh -w` (tun layer 3) | ❌ Root su entrambi i lati, TCP-over-TCP (meltdown sotto perdita), è una VPN non un port-forward. Fuori scope: per L3 c'è già `bore vpn` |
| Incapsulare UDP nei canali (à la `ssh -R` + socat) | ❌ Richiede logica applicativa lato client ⇒ perde il vantaggio "zero-install" |

**Conclusione netta**: un tunnel creato via SSH viaggia **sempre e solo sul relay TCP**.
Se per un certo tunnel il path UDP/QUIC è fondamentale, quel tunnel deve usare il client
bore nativo. La coesistenza è totale: sullo stesso server (e sulla stessa 443) i client
nativi continuano ad avere `--udp` con hole-punch/QUIC; l'endpoint QUIC su UDP 443 non è
toccato dal gateway. Il gateway deve **avvisare, mai ignorare silenziosamente** (filosofia
bore): se l'utente passa `udp=on` nei parametri → `warn` sul canale stderr SSH.

### 2.5 Passaggio parametri: 3 canali complementari

Priorità proposta: **opzioni per-chiave** (authorized_keys) > **stringa comando exec** >
**variabili d'ambiente** > default server.

1. **Stringa comando** (consigliato; funziona anche con autossh):
   ```bash
   ssh -p 443 -R mysub:80:localhost:8080 bore.mydomain.tld -- \
       'notes="api di prod" max-conns=512 basic-auth=user:pass'
   ```
   La stringa arriva al gateway come richiesta `exec`; parsing `chiave=valore` (quoting
   shell-like). Senza comando (`-N`) valgono i default. Il gateway tiene il canale aperto
   (equivale a `-N`) e ci scrive gli esiti (URL vhost, porta assegnata, warning).
2. **Variabili d'ambiente** (per config statica in `~/.ssh/config`):
   ```
   Host bore
     SetEnv BORE_NOTES=api-prod BORE_MAX_CONNS=512
   ```
   Il gateway accetta env `BORE_*` (richiesta `env` SSH; russh la espone).
3. **Opzioni per-chiave** nel file chiavi (vince su tutto — è policy dell'amministratore):
   ```
   permit="vhost/mysub,secret/ci-*",max-conns=256,notes="ci runner" ssh-ed25519 AAAA... ci@runner
   ```

**Tabella completa flag binario → SSH** (per i 3 tipi di tunnel; "param" = canale 1/2/3):

| Flag bore | Via SSH | Come |
|---|---|---|
| `local_port` / `--local-host` | ✅ | Dalla spec `-R …:host:porta` (li sceglie il client SSH) |
| `--to` / `-p` (porta remota) | ✅ | Host/porta del comando ssh; porta pubblica nel campo port di `-R` |
| `--tcp-secret-id` | ✅ | bind_address di `-R` (provider) / host di `-L` (consumer) |
| `--port` (public) | ✅ | Campo port di `-R` (`0` = assegnata dal server, riportata via SSH e stampata da OpenSSH: "Allocated port …") |
| `--subdomain` (vhost) | ✅ | bind_address di `-R` |
| `--id` (vhost client-id) | ⚠️ | **Non supportato via SSH**: l'identità del tunnel (routing vhost + proprietà subdomain riservati) è la chiave/label SSH autenticata (`grant.identity`), mai un `id=` fornito dal client — onorarlo lascerebbe una chiave qualsiasi reclamare le route riservate di un'altra identità. Un `id=` esplicito produce un warning, non viene silenziosamente applicato né ignorato (I-SSH2). |
| `--notes` | ✅ | param `notes=` |
| `--max-conns` | ✅ | param `max-conns=` (semaforo lato gateway, parità col nativo) |
| `--basic-auth` | ⚠️ | param `basic-auth=` — enforcement lato gateway, solo tunnel HTTP (vhost/public-http). §2.2 |
| `--webserver-log*` | ✅ | param `webserver-log=on` (weblog server-side esistente) |
| `--backend-tls` / `--backend-tls-sni` | ✅ (vhost) | param `backend-tls=on` / `backend-tls-sni=<name>` — il gateway origina TLS verso il backend HTTPS locale (cert self-signed accettato). Solo vhost; su public/secret produce un warning. Vedi §6.14 |
| `--local-proxy-port` (proxy) | ✅ | bind locale di `-L` (lato client SSH) |
| `--auto-reconnect` | ✅ | autossh/systemd (client-side) |
| `--secret` (HMAC) | n/a | Sostituito dall'auth SSH (chiavi/password) |
| `--insecure` | n/a | Sostituito da known_hosts/host-key pinning SSH |
| `--udp`, `--stun-server`, `--upnp`, `--try-port-prediction`, `--nat-udp-*`, `--carriers` | ❌ | Impossibili sul tratto SSH → `warn` esplicito sul canale, mai silenzio |
| `--https` / `--force-https` | ✅ (public) | param `https=`/`force-https=` — vedi §6.10 (implementato, non solo pianificato) |

Requisito "devono essere tutti disponibili": **tutti i parametri con significato server-side
sono disponibili**; quelli che descrivono il *trasporto client* (UDP/carriers/hole-punch) non
possono esistere senza il client bore — il gateway li rifiuta rumorosamente con il perché.

### 2.6 Stabilità (con §2.11): difesa a 4 strati

1. **TCP keepalive**: `shared::tune_tcp` (SO_KEEPALIVE 15 s + TCP_NODELAY) su ogni socket
   accettato — invariante bore esistente, si applica anche alle connessioni SSH.
2. **Keepalive SSH lato server (interno)**: il gateway manda `keepalive@openssh.com` (global
   request con want_reply) ogni **1 s** (`SSH_KEEPALIVE_INTERVAL`) e chiude+reappa la
   connessione dopo **15 s** senza traffico (`SSH_CTRL_TIMEOUT`, piano 005 D9) — lo stesso
   deadline che il server applica ai client nativi (`liveness::TRANSPORT_REAP_FLOOR`), e
   l'invariante del "zombie-entry reaper": una connessione SSH half-open non deve mai lasciare
   entry fantasma nei registry (vhost/secret/admin). Le registrazioni sono RAII come oggi:
   il drop del handler SSH rilascia subdomain/secret-id/porta.
3. **Keepalive lato client**: `ServerAliveInterval/CountMax` (§2.8) — rileva il server morto
   e fa uscire ssh ⇒ autossh/systemd riavvia.
4. **Supervisione client**: `autossh -M0` (il monitoraggio via porte -M è legacy: meglio
   affidarsi a ServerAlive) oppure unità systemd con `Restart=always` (§2.7).

**Race di riconnessione (il glitch classico)**: il client riparte prima che il server abbia
reappato la vecchia sessione ⇒ "subdomain already live" ⇒ loop di flap. Soluzione: **takeover
per stessa identità** — se la nuova sessione autentica con la *stessa chiave/identità* che
possiede l'entry esistente, il gateway sfratta la vecchia sessione e insedia la nuova
(comportamento alla sish). Identità diversa ⇒ rifiuto come oggi. Questo rende la riconnessione
deterministica invece che dipendente dal timing del reaper.

### 2.7 Critica dei comandi d'esempio

Due comandi su quattro **non passano il parser di OpenSSH**, e mancano le opzioni di stabilità.

| Originale | Problema |
|---|---|
| `ssh -p 443 -R mysubdomin:80:localhost:8080 bore.mydomain.tld` | ✅ Sintassi valida (bind_address non numerico + port). Manca `-N`/opzioni keepalive |
| `ssh -p 443 -R tcp-secret-id:localhost:8080 bore.mydomain.tld` | ❌ **Invalido**: forma a 3 campi ⇒ il 1° campo deve essere una *porta numerica* → "Bad remote forwarding specification". Serve la forma a 4 campi con porta `0` |
| `ssh -p 443 -L localhost:8899:tcp-secret-id bore.mydomain.tld` | ❌ **Invalido**: a `-L` manca la porta di destinazione → forma `-L 8899:host:porta`. Serve `:0` finale |
| `autossh … proxy secret` | ❌ Copia/incolla: ripete la riga `-R` del provider invece della `-L` del consumer |

**Comandi corretti** (convenzione: porta `80`/`443` + label ⇒ vhost; porta `0` + label ⇒
secret; porta numerica senza label ⇒ public — con prefissi espliciti `vhost/`, `secret/`
come override anti-ambiguità):

```bash
# Opzioni di stabilità comuni (o in ~/.ssh/config, vedi sotto)
OPTS='-o ExitOnForwardFailure=yes -o ServerAliveInterval=2 -o ServerAliveCountMax=7
      -o ConnectTimeout=10 -o TCPKeepAlive=yes'

# VHOST: mysub.bore.mydomain.tld → localhost:8080
ssh $OPTS -p 443 -R mysub:80:localhost:8080 bore.mydomain.tld
autossh -M0 $OPTS -p 443 -R mysub:80:localhost:8080 bore.mydomain.tld

# PUBLIC: porta pubblica 9005 → localhost:8080   (porta 0 = assegnata dal server)
ssh $OPTS -p 443 -R 9005:localhost:8080 bore.mydomain.tld

# SECRET provider: registra "tcp-secret-id" → localhost:8080   (nota il ":0")
ssh $OPTS -p 443 -R tcp-secret-id:0:localhost:8080 bore.mydomain.tld

# SECRET consumer: localhost:8899 → provider "tcp-secret-id"   (nota il ":0")
ssh $OPTS -p 443 -L 8899:tcp-secret-id:0 bore.mydomain.tld
autossh -M0 $OPTS -p 443 -L 8899:tcp-secret-id:0 bore.mydomain.tld

# Con parametri (al posto di -N):
ssh $OPTS -p 443 -R mysub:80:localhost:8080 bore.mydomain.tld -- 'notes="demo" max-conns=128'
```

`~/.ssh/config` equivalente (consigliato — i comandi si riducono a `ssh bore-vhost`):

```
Host bore-vhost
  HostName bore.mydomain.tld
  Port 443
  RemoteForward mysub:80 localhost:8080
  ExitOnForwardFailure yes
  ServerAliveInterval 2
  ServerAliveCountMax 7
  ConnectTimeout 10
```

Unità systemd (alternativa robusta ad autossh):

```ini
[Unit]
Description=bore ssh tunnel (vhost mysub)
After=network-online.target
[Service]
ExecStart=/usr/bin/ssh -F /etc/bore/ssh_config bore-vhost
Restart=always
RestartSec=3
[Install]
WantedBy=multi-user.target
```

Note ulteriori:
- `autossh -M0` corretto (niente porte di echo; si affida a ServerAlive). Aggiungere
  `AUTOSSH_GATETIME=0` in ambiente, altrimenti autossh NON riavvia se la prima connessione
  fallisce (default 30 s di "gate").
- `ExitOnForwardFailure=yes` è **obbligatorio**: senza, una sessione con forward rifiutato
  (es. subdomain occupato) resta viva "vuota" e autossh non riavvia mai.
- bind_address di `-R 9005:…` (OpenSSH manda `localhost` se omesso): il gateway lo ignora e
  binda secondo la semantica bore (`--bind-tunnels`) — divergenza documentata da sshd
  (`GatewayPorts`), che qui non ha senso.

### 2.8 Parametri SSH lato client: sì, tutti

`ServerAliveInterval`, `ServerAliveCountMax`, `ConnectTimeout`, `TCPKeepAlive`,
`ExitOnForwardFailure`, `Compression`, `Ciphers`, `IdentityFile`, `BatchMode`, ecc. sono
implementati interamente dal client OpenSSH: il gateway li "supporta" gratis. Unico requisito
server-side: **rispondere** alle global request di keepalive (qualunque risposta, anche
failure, azzera il contatore ServerAlive del client — russh lo gestisce). Profilo consigliato
per tunnel non presidiati: `ServerAliveInterval=2`, `CountMax=7` (rilevazione server morto
≈ 14 s), `BatchMode=yes` (mai prompt interattivi), `Compression` solo per payload
comprimibili (per stream già compressi/cifrati è CPU sprecata). L'intervallo deve restare
corto per non trasformare un flick in una riconnessione: il primo probe del client dopo un
flick, se perso, viene ritrasmesso da TCP sulla scala ~0.2, 0.6, 1.4, 3, 6, 12.6 s, quindi
arriva fino a `intervallo + 12.6 s` dopo l'ultimo byte — con 2 s (14.6 s) resta sotto il
reaper server di 15 s, con 5 s (17.6 s) no.

### 2.9 Autenticazione a chiavi pubbliche con hot-reload

- Flag: `--ssh-authorized-keys-dir /etc/bore/authorized_keys.d/`.
- Formato: file in formato `authorized_keys` standard (uno o più per file — un file per
  identità/team è comodo per il provisioning), con colonna opzioni supportata (subset):
  `permit="vhost/mysub,secret/ci-*,port/9005-9020"`, `max-conns=`, `notes=`, `deny-public`,
  ecc. Le opzioni per-chiave **vincono** sui parametri passati dal client (policy admin).
- **Hot-reload by construction**: la directory viene ri-scandita **a ogni tentativo di
  auth** (aggiungere/togliere una chiave = efficace alla connessione successiva, zero
  restart, zero watcher). Cache per `(path, mtime)` per non ri-parsare sotto gli scan dei
  bot. Nessuna dipendenza da inotify (portabilità).
- Revoca: la rimozione della chiave blocca le **nuove** sessioni; le sessioni vive restano
  (documentato). Opzione v2: sweep periodico che termina le sessioni la cui chiave è sparita.
- L'identità (commento della chiave o nome file) finisce nell'admin dashboard come owner
  del tunnel.

### 2.10 Autenticazione a password multiple con hot-reload

- Flag: `--ssh-passwords-file /etc/bore/passwords` — una credenziale per riga:
  ```
  # label:hash
  ci-runner:$argon2id$v=19$m=65536,t=3,p=1$…
  fabio:$argon2id$…
  ```
- **Più password valide contemporaneamente**: il tentativo è verificato contro tutte le
  righe; la `label` della riga vincente diventa l'identità (admin/notes/takeover). Lo
  username SSH è libero (usato solo come etichetta secondaria).
- Hash **argon2id obbligatorio** consigliato (mai plaintext su disco); un sottocomando
  `bore hash-password` per generare le righe.
- Hot-reload identico alle chiavi: rilettura a ogni tentativo + cache mtime.
- Avvertenze esplicite da documentare:
  - `autossh` non presidiato + password ⇒ serve `sshpass`/`SSH_ASKPASS` (la password finisce
    in ENV o file) → **le chiavi restano il default raccomandato**; le password sono il
    ripiego per ambienti dove distribuire chiavi è impraticabile.
  - argon2 è volutamente costoso ⇒ vettore DoS sul thread di auth: cap di verifiche
    concorrenti + rate-limit per IP (§2.12-sicurezza).

### 2.11 Gestione glitch / cadute / keepalive interno

Coperto in §2.6 (4 strati + takeover). Aggiunte specifiche:

- **Glitch brevi (< keepalive)**: TCP assorbe; i canali SSH riprendono da soli. Nessuna
  azione.
- **Half-open (NAT reboot, cavo staccato, cambio IP)**: rilevato dal lato client in ≈ 14 s
  (ServerAlive 2×7) e dal lato server in 15 s (reaper). Il reaper server è
  indispensabile per liberare subdomain/secret-id/porta pubblica: senza, un client
  morto silenziosamente terrebbe occupato il nome fino al timeout TCP del kernel (ore) —
  stessa lezione del reaper secret esistente.
- **Caduta server**: il client esce (ServerAlive) → autossh/systemd ritenta con backoff
  (`RestartSec`), riconnessione = ri-registrazione completa (idempotente grazie al takeover).
- **Caduta del servizio locale** (il `localhost:8080` dietro il tunnel): connessioni al
  target rifiutate ⇒ il canale si chiude per-connessione; il tunnel resta su. Parità col
  comportamento nativo.
- **Ordine di spegnimento pulito**: alla SIGTERM del server, inviare
  SSH_MSG_DISCONNECT ai client prima di chiudere — i client autossh ripartono subito verso
  il server nuovo invece di aspettare il timeout.

### 2.12 Cose non chieste ma rilevanti

1. **Host key del server**: generare ed25519 al primo avvio e **persisterla**
   (`--ssh-host-key-file`, default nella dir dati; nel container → volume). Senza
   persistenza ogni riavvio cambia fingerprint ⇒ `StrictHostKeyChecking` fa fallire tutti
   gli autossh (MITM warning). Documentare il pinning in known_hosts lato client.
2. **Superficie d'attacco**: un banner SSH sulla 443 attira scanner ovunque. Contromisure:
   niente shell/pty/sftp (si accettano SOLO `tcpip-forward`, `direct-tcpip`, `exec` per i
   parametri, `env`, keepalive — tutto il resto → disconnect), timeout pre-auth 30 s,
   max 3 tentativi per connessione, cap connessioni pre-auth per IP, solo algoritmi moderni
   (ed25519, rsa-sha2-*; niente ssh-rsa/SHA-1), log strutturato dei tentativi (compatibile
   fail2ban), opzionale banner vuoto/neutro.
3. **Auth bore esistente**: `--secret` (HMAC) resta per i client nativi; l'auth SSH è
   indipendente e per-identità. Un server può esigere entrambi i mondi con policy diverse.
4. **Admin dashboard**: badge `transport: ssh` + identità (chiave/label) per riga; contatori
   TX/RX riusano `CountingStream` come oggi. Nessun cambiamento wire.
5. **Ambiguità naming**: `-R foo:80` (vhost) vs `-R foo:0` (secret) è un'euristica; i
   prefissi espliciti `vhost/foo`, `secret/foo` nel bind_address sono l'override che
   elimina ogni ambiguità (e permettono futuri namespace, es. `tls/foo` per SNI-passthrough).
6. **UX degli esiti**: il gateway scrive sul canale (stderr della sessione) le informazioni
   vitali: URL vhost assegnati (`https://mysub.bore.mydomain.tld`), porta pubblica assegnata,
   warning parametri ignorati, motivo dei rifiuti. Con `-N` OpenSSH le mostra comunque.
7. **Multi-tunnel per sessione**: più `-R`/`-L` sulla stessa connessione = N tunnel con un
   solo processo autossh. Da supportare esplicitamente (registrazioni multiple per sessione,
   teardown parziale su `cancel-tcpip-forward`).
8. **Windows/macOS/router**: OpenSSH è ovunque ⇒ il gateway estende di fatto la copertura
   client di bore a piattaforme dove il binario non arriva (o non è compilato), gratis.
9. **Crate `russh`**: puro Rust, tokio-native, mantenuto, server API completa
   (auth pubkey/password, global request, canali direct/forwarded-tcpip, exec/env). Da
   verificare in fase di spike: performance del path dati (throughput canale vs yamux),
   audit dipendenze. Piano B: `libssh2` via FFI (scartato di default: C, blocking).
10. **Testing** (bozza): unit per parser spec/params/authorized-options; e2e
    `scripts/ssh_gateway_test.sh` in netns con client OpenSSH reale (vhost/public/secret
    provider+consumer, takeover, reaper half-open via `iptables DROP`, password+chiavi,
    hot-reload a caldo, demux 443 con tutti e 4 i protocolli mescolati); gate CI dedicato.
11. **Fuori scope dichiarato (v1)**: `ssh -D` (SOCKS dinamico), `ssh -w` (tun), SFTP,
    forwarding UDP simulato, `bore transfer` via SSH, terminazione `--https` per public
    tunnel via gateway. (SSH-over-TLS invece È in v1 — D-SSH4.)

---

## 3. Superficie di implementazione stimata (per il piano futuro — NON in questo task)

| Area | File | Natura |
|---|---|---|
| Demux 443 pre-TLS | `src/server.rs` (accept loop + `route_connection`), `src/prefixed.rs` | Estensione peek: `SSH-`/0x16/HTTP/yamux, gated da flag |
| Gateway SSH | `src/sshgw.rs` (nuovo, ~grosso) | russh server, auth stores hot-reload, parser -R/-L/exec/env, keepalive+reaper, mapping → registry |
| Astrazione link | `src/server.rs`, `src/secret.rs`, `src/vhost.rs`, `src/mux.rs` | `ClientLink` (yamux vs canale SSH), STREAM_READY confinato nell'impl yamux |
| Enforcement gateway | `src/vhost.rs`/`src/sshgw.rs` | basic-auth 401 server-side per tunnel HTTP via SSH |
| Admin | `src/admin.rs`, frontend | Campo `transport`, identità |
| CLI | `src/main.rs` | Flag `--ssh-gateway*`, sottocomando `bore hash-password` |
| Build | `Cargo.toml` | feature `ssh-gateway` (russh, argon2) |
| Test | `tests/`, `scripts/ssh_gateway_test.sh` | Unit + e2e netns + CI |
| Docs | `docs/ssh-gateway/SSH_GATEWAY.md` (questo file → guida utente), compose | Esempi, security notes |

Invarianti da sancire nel piano: **I-SSH1** (flag off ⇒ byte-identico), **I-SSH2** (parametri
non supportati via SSH ⇒ warn esplicito, mai silenzio), **I-SSH3** (keepalive 1 s/reaper 15 s,
stesso deadline dei client nativi; nessuna entry fantasma), **I-SSH4** (STREAM_READY mai sul
canale SSH), **I-SSH5** (takeover solo a parità di identità).

---

## 4. Decisioni prese (2026-07-03, confermate dall'owner)

| ID | Decisione |
|---|---|
| **D-SSH1** | Naming `-R`: **euristica + prefissi**. Porta 80/443+label ⇒ vhost, porta 0+label ⇒ secret, porta numerica ⇒ public; `vhost/`/`secret/` nel bind_address come override esplicito anti-ambiguità |
| **D-SSH2** | **Takeover a parità di identità**: una nuova sessione autenticata con la stessa chiave/label sfratta la sessione esistente che detiene il nome (riconnessione autossh deterministica); identità diversa ⇒ rifiuto |
| **D-SSH3** | Password file: **solo hash argon2id** (`label:$argon2id$…`, generati con `bore hash-password`); niente plaintext su disco; cap sulle verifiche concorrenti anti-DoS |
| **D-SSH4** | **SSH-over-TLS in v1**: demux a doppio strato (peek plain → TLS accept → secondo peek); i client dietro DPI-only-TLS entrano via `ProxyCommand openssl s_client` |

Domanda residua (non bloccante per il piano): **porta 7835** — mantenerla esposta per
retro-compatibilità dei client nativi esistenti o consolidare tutto su 443? Default proposto:
mantenerla nel compose finché i client in campo non sono migrati, poi rimuoverla dal mapping.

**Risoluzione (2026-07-04):** 7835 resta esposta nei compose file di default (vedi
`docker/docker-compose.server.yml`/`docker-compose.server.prod.yml`) — nessun client nativo
esistente deve cambiare `--to`. Il gateway SSH non richiede una porta dedicata: senza
`--ssh-port`, il demux (§2.3, implementato in `src/sshgw.rs`/`src/server.rs`) lo instrada sulla
STESSA porta di controllo già pubblicata (7835 e/o 443, a seconda della topologia).

---

## 5. Riferimenti

- Prior art: sish (https://github.com/antoniomika/sish), serveo, localhost.run, tuns.sh
- RFC 4254 (SSH Connection Protocol: `tcpip-forward`, `forwarded-tcpip`, `direct-tcpip`)
- sslh (demux multi-protocollo su una porta; strategia timeout-⇒-SSH)
- Codice bore citato: `server.rs:983-1085` (accept/demux), `mux.rs:23-112` (astrazione
  stream), `secret.rs:254/441/688` (provider/consumer/relay), `vhost.rs:160/536/772/1168`
  (routing/registrazione/relay), `admin_http.rs:46` (byte-peek HTTP), `prefixed.rs` (replay),
  `auth.rs` (HMAC nativo), `shared.rs` (CONTROL_PORT, heartbeat/timeout)

---

## 6. Guida operativa

> Ogni comando in questa sezione è stato eseguito davvero contro un `bore server` locale
> (build `--release --features vpn,ssh-gateway`) durante la stesura — gli output riportati
> sono reali, non ricostruiti a mano.

### 6.1 Avvio del server

```
bore server \
    --control-port 7835 \
    --admin-token "$(openssl rand -hex 24)" \
    --vhost-base-domain bore.example.com --vhost-http-port 7835 \
    --ssh-gateway \
    --ssh-host-key-file /etc/bore/ssh/host_key.pem \
    --ssh-authorized-keys-dir /etc/bore/ssh/authorized_keys.d \
    --ssh-passwords-file /etc/bore/ssh/passwords
```

Al primo avvio, se `--ssh-host-key-file` non esiste ancora, viene generato e il fingerprint
loggato (formato reale osservato):

```
INFO bore_cli::sshgw: ssh-gateway: generated new ed25519 host key path=/etc/bore/ssh/host_key.pem
INFO bore_cli::sshgw: ssh-gateway: host key ready path=/etc/bore/ssh/host_key.pem fingerprint=SHA256:3a5zdjovpFe3Y/XtIiDSgigHLPvbB3OekBd1g7QdLJw
```

`--ssh-gateway` richiede **almeno una** fra `--ssh-authorized-keys-dir`/`--ssh-passwords-file`
— senza nessuna delle due il server fallisce all'avvio (fail-fast, non un gateway silenziosamente
inaccessibile). Senza `--ssh-port`, SSH è servito in demux sulla STESSA porta di controllo
(§2.3/§6.6) — nessuna porta aggiuntiva da aprire nel firewall.

### 6.2 Provisioning di una chiave cliente

```
ssh-keygen -t ed25519 -N '' -f ~/.ssh/id_ed25519_bore -C "laptop"
```

Copiare la SOLA pubkey (`~/.ssh/id_ed25519_bore.pub`) in un file dentro
`--ssh-authorized-keys-dir` (un file per operatore o per gruppo — `KeyStore` legge OGNI file
extensionless o `.pub` nella directory, non serve un unico `authorized_keys` monolitico):

```
# /etc/bore/ssh/authorized_keys.d/laptop
ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOM1XMK7LrZvfZ+evuz//FtdfjgeVCphVmy1d95Ze0Ov laptop
```

Il commento finale della riga (`laptop` sopra) diventa l'**identità** usata per il logging
admin (`identity` nella riga `/admin/api/v1/*`) e per il takeover a parità di identità (D-SSH2,
§6.5). Opzioni per-chiave (tutte facoltative, davanti alla chiave, separate da spazio):

```
permit="vhost/laptop-*",max-conns=50,notes="dev laptop" ssh-ed25519 AAAA... laptop
```

### 6.3 Password auth (alternativa/aggiuntiva alle chiavi)

```
$ echo -n 'correct-horse-battery-staple' | bore hash-password
$argon2id$v=19$m=19456,t=2,p=1$aiFZvnWxcXKlASwnEMrDwQ$SG8n3dO+w9RDJv9poqlI+kGkLfLQVt5dsuxwURkvPno
add to the passwords file as: <label>:$argon2id$v=19$m=19456,t=2,p=1$aiFZvnWxcXKlASwnEMrDwQ$SG8n3dO+w9RDJv9poqlI+kGkLfLQVt5dsuxwURkvPno
```

Aggiungere la riga `<label>:<hash>` esattamente come stampata al file puntato da
`--ssh-passwords-file` (mai la password in chiaro sul disco — solo l'hash argon2id). Il file è
ricaricato ad ogni tentativo di autenticazione (hot-reload "by construction", D-SSH3), quindi
aggiungere/ruotare una password non richiede il riavvio del server.

Login con password reale (verificato):

```
$ sshpass -p 'wrong-password' ssh -p 7835 -R 9999:localhost:8080 alice@bore.example.com
alice@bore.example.com: Permission denied (publickey,hostbased,keyboard-interactive).
```

```
$ sshpass -p 'correct-horse-battery-staple' ssh -p 7835 -R 9998:localhost:8080 alice@bore.example.com &
$ curl localhost:9998/
hello
```

### 6.4 `~/.ssh/config`

```
Host bore
    HostName bore.example.com
    Port 7835
    User tunnel
    IdentityFile ~/.ssh/id_ed25519_bore
    IdentitiesOnly yes
    ServerAliveInterval 2
    ServerAliveCountMax 7
    ExitOnForwardFailure yes
```

`User` è ignorato lato server per i forward public/vhost/secret (l'auth è per
chiave/password). Le operazioni jump fanno eccezione: richiedono che lo username coincida
esattamente con il basename del file chiave o con la label della password (§6.15). Poi:

```
ssh -R vhost/myapp:0:localhost:8080 bore    # vhost
ssh -R 9005:localhost:8080 bore              # public
ssh -R secret/tcp-id:0:localhost:8080 bore   # secret provider
ssh -L 8899:tcp-id:1 bore                    # secret consumer (porta finale IGNORATA, deve essere solo != 0)
```

#### 6.4a Mai `-N`, per nessuna modalità

`-N` (`SessionType=none`) dice a OpenSSH di non aprire **nessun canale sessione** — non
solo "niente shell": nessun canale, punto (confermato empiricamente, non solo dedotto dalla
spec). Senza un canale, il gateway non ha modo di scrivere né i warning (`exec`-carried
params, §2.5) né il banner di stato del tunnel (§6.11) — il terminale resta muto e basta,
con o senza parametri. Omettendo `-N`, OpenSSH apre comunque il canale e richiede una shell
interattiva per default (comportamento standard, non specifico di bore); il gateway la
accetta silenziosamente e la usa come canale di stato — non si comporta come una vera shell
(niente prompt, niente esecuzione comandi) e non chiude più la connessione per questo (era
un bug reale: un `ssh -R secret/id:0:localhost:8080 host` senza `-N` veniva rifiutato con
"interactive shells are not supported" e l'INTERA connessione chiudeva, uccidendo il forward
appena concesso — OpenSSH tratta il fallimento della propria sessione "primaria" come motivo
per disconnettersi del tutto, portandosi dietro ogni altro canale/forward attivo). Fix e
banner sono la stessa modifica: il canale ora resta sempre aperto quando c'è qualcosa da
riportare.

### 6.5 Esempio verificato: tunnel vhost end-to-end

```
$ ssh -i id_ed25519_bore -p 7835 -f -R vhost/mysub:0:localhost:18080 localhost
$ curl -H "Host: mysub.bore.example.com" http://<server>:7835/
hello
$ curl -s -H "Authorization: Bearer $ADMIN_TOKEN" http://<server>:7835/admin/status/data \
    | python3 -m json.tool | grep -A2 '"transport"'
            "transport": "ssh",
            "identity": "laptop"
```

**Takeover a parità di identità** (D-SSH2, verificato): una SECONDA sessione con la STESSA
chiave che richiede lo STESSO nome sostituisce la prima invece di essere rifiutata — utile per
`autossh`/riconnessioni deterministiche dopo un riavvio di rete:

```
$ ssh -i id_ed25519_bore -p 7835 -R vhost/mysub:0:localhost:18080 localhost
Allocated port 1 for remote forward to localhost:18080
```

(la prima sessione viene sfrattata silenziosamente sul lato server; la porta `1` è il
placeholder RFC 4254 per un forward vhost, che non ha una vera porta in ascolto — vedi §2.7).

Con `permit=` restrittivo, un'etichetta non concessa è rifiutata (verificato, chiave con
`permit="vhost/allowed-*"` che prova `vhost/notallowed`):

```
$ ssh -i id_restricted -p 7835 -R vhost/notallowed:0:localhost:18080 localhost
Error: remote port forwarding failed for listen port 0
```

mentre un'etichetta che rientra nel pattern funziona:

```
$ ssh -i id_restricted -p 7835 -f -R vhost/allowed-app:0:localhost:18080 localhost
$ curl -H "Host: allowed-app.bore.example.com" http://<server>:7835/
hello
```

### 6.6 SSH-over-TLS (D-SSH4)

Per client dietro un DPI/firewall che permette solo TLS in uscita, o quando la porta 443 è
condivisa con TLS nativo (§2.3): usare `ProxyCommand` con `openssl s_client` per incapsulare
la sessione SSH dentro una connessione TLS verso lo stesso control port:

```
ssh -o ProxyCommand='openssl s_client -quiet -verify_quiet -connect bore.example.com:443' \
    -R vhost/myapp:0:localhost:8080 dummy-host
```

`-verify_quiet` accetta anche un certificato non verificabile localmente (comodo per un
self-signed di test); in produzione con un certificato CA-emesso lasciare la verifica attiva
rimuovendo il flag. Il server rileva il prefisso `SSH-` dopo l'handshake TLS e instrada al
gateway (`demux_post_tls`, 6.2) esattamente come sul percorso plain.

Consigliato: aggiungere `-alpn ssh` al comando `s_client`. Il demux classifica l'offerta ALPN
del ClientHello (§2.3, accortezza 3): con `-alpn ssh` la connessione va al gateway SSH
immediatamente, senza i 2 s di attesa del fallback a silenzio — e resta correttamente separata
dal traffico browser (che offre `h2`/`http/1.1`) sulla stessa porta:

```
ssh -o ProxyCommand='openssl s_client -quiet -verify_quiet -alpn ssh -connect bore.example.com:443' \
    -R vhost/myapp:0:localhost:8080 dummy-host
```

### 6.7 systemd (client persistente con autossh)

```ini
# /etc/systemd/system/bore-tunnel.service
[Unit]
Description=bore SSH tunnel (autossh)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
Environment=AUTOSSH_GATETIME=0
Environment=AUTOSSH_POLL=30
ExecStart=/usr/bin/autossh -M 0 \
    -o "ServerAliveInterval=2" -o "ServerAliveCountMax=7" \
    -o "ExitOnForwardFailure=yes" -o "StrictHostKeyChecking=yes" \
    -i /etc/bore/client_key -p 7835 \
    -R vhost/myapp:0:localhost:8080 tunnel@bore.example.com
Restart=always
RestartSec=5
User=bore-client

[Install]
WantedBy=multi-user.target
```

`AUTOSSH_GATETIME=0` disabilita il periodo di grazia iniziale di autossh (altrimenti un fallimento
nei primi 30s non viene considerato "instabile" e non fa ripartire subito) — utile perché il
takeover (D-SSH2) rende una riconnessione rapida sicura anche se la sessione precedente non è
ancora scaduta. `StrictHostKeyChecking=yes` con un `known_hosts` pre-popolato (§6.8) è la scelta
corretta in produzione — l'esempio con `no` nel resto di questa guida è solo per i comandi ad-hoc
di verifica.

### 6.8 Fingerprint pinning dell'host key

Il fingerprint stampato all'avvio (§6.1) va fissato lato client invece di fidarsi del
TOFU (trust-on-first-use) di default:

```
$ ssh-keygen -l -E sha256 -f /etc/bore/ssh/host_key.pem
256 SHA256:3a5zdjovpFe3Y/XtIiDSgigHLPvbB3OekBd1g7QdLJw (ED25519)
```

Popolare `known_hosts` sul client una volta, offline (non via `ssh` interattivo la prima volta):

```
echo "bore.example.com:7835 ssh-ed25519 AAAA...<pubkey del server, non del client>" >> ~/.ssh/known_hosts
```

La pubkey del server si ricava da `ssh-keyscan -p 7835 bore.example.com` la prima volta **su un
canale fidato** (es. dalla stessa macchina server, o via un canale out-of-band) — poi ogni
riconnessione verifica contro quella riga fissa, non contro un nuovo TOFU.

### 6.9 Troubleshooting

| Messaggio / sintomo | Causa | Rimedio |
|---|---|---|
| `Error: remote port forwarding failed for listen port 0` | `permit=` della chiave non copre l'etichetta richiesta, oppure l'etichetta è già presa da un'identità DIVERSA (mai da un tunnel nativo — trust domain diversi) | Controllare `permit=` nel file authorized_keys della chiave; se il nome è legittimamente conteso, usare un'etichetta diversa |
| `bore ssh-gateway: this key's permit= list does not allow vhost/<label>` (visibile solo se il client apre un canale sessione, es. senza `-N`) | come sopra | come sopra |
| `bore ssh-gateway: subdomain '<label>' already in use` / `tcp-secret-id '<id>' already in use` | stessa etichetta già registrata da un'identità diversa | scegliere un'altro nome, o autenticarsi con la STESSA chiave/label del detentore per un takeover legittimo |
| `alice@host: Permission denied (publickey,hostbased,keyboard-interactive)` | chiave non in nessun file di `--ssh-authorized-keys-dir`, o password errata/non nel formato `label:$argon2id$...` | verificare che il file authorized_keys contenga la pubkey esatta; rigenerare l'hash con `bore hash-password` |
| `Received disconnect ...: Too many authentication attempts` / `Too many authentication failures` | il client ha offerto più di `SSH_MAX_AUTH_ATTEMPTS` (6) richieste rifiutate: il probe `none` + ogni chiave non autorizzata nell'agent contano. Comportamento CORRETTO (GHSA-g6xm, il limite è ora applicato) | `ssh -o IdentitiesOnly=yes -i <chiave>` così il client offre solo la chiave giusta |
| `bore ssh-gateway: <flag>: not available via SSH ingress; use the native bore client` | uno tra `udp`/`carriers`/`stun-server`/`upnp`/`try-port-prediction`/`nat-udp-preferred-port`/`auto-reconnect` passato via `exec`/env — non disponibile sul tratto SSH (§2.2/I-SSH2) | usare il client bore nativo per quella funzionalità, oppure ignorare l'avviso se il default va bene |
| `bore ssh-gateway: <key>: unknown parameter` | typo in un parametro `exec`/env, o parametro non ancora supportato | controllare l'elenco parametri in §3/CLAUDE.md |
| Il tunnel si blocca dopo ~15 s di silenzio di rete e il forward sparisce dall'admin | comportamento CORRETTO — reaper keepalive (I-SSH3, `SSH_CTRL_TIMEOUT`=15 s): la sessione non ha risposto a nessun keepalive per 15 s; non un bug | far girare il client sotto `autossh`/systemd perché si riconnetta da solo; `ServerAliveInterval=2 ServerAliveCountMax=7` — un intervallo più lungo fa costare una riconnessione anche a un flick breve |
| `bore ssh-gateway: interactive shells are not supported; ... This channel stays open either way.` | informativo, NON un errore fatale (§6.4a) — comparso perché niente è ancora registrato su questa connessione: o una sessione interattiva genuina (nessun `-R`/`-L`), o un secret *consumer* (`-L`) la cui prima connessione proxata non è ancora arrivata (il server non ha modo di saperlo prima) | se intendevi creare un tunnel controlla il comando; altrimenti nessuna azione richiesta — il canale NON viene chiuso, la connessione resta viva |
| `ssh: connect to host ... port 443: Connection refused` con `ProxyCommand openssl s_client` | il server non ha TLS configurato su quella porta, o `--ssh-gateway` non è abilitato | verificare `--cert-file`/`--key-file` sul server e che la porta sia quella del control port |
| Nessun banner SSH entro qualche secondo su una connessione raw (diagnostica) | il gateway non è abilitato su quella porta, o si sta parlando con la porta sbagliata | connettersi al control port corretto; senza `--ssh-gateway` il comportamento è quello bore nativo (nessun demux) |

### 6.10 `https=on`/`force-https=on` su tunnel public (verificato)

A differenza della vhost (HTTPS già gestito lato server via `vhost.yml`), un tunnel
**public** SSH-originato termina TLS solo se richiesto esplicitamente col param `https=on`,
riusando lo stesso `edge::accept` del client nativo `bore local --https`. Richiede un
certificato server configurato (`--cert-file`/`--key-file`):

`https=`/`force-https=` non hanno alcun effetto su vhost (governato da `--vhost-mode`) o su
secret provider (relay TCP opaco, niente layer HTTP) — passarli comunque produce un warning
esplicito (`<key>: not applicable to <vhost|secret provider> tunnels; ignoring`), mai un
no-op silenzioso (I-2; bug-hunt 2026-07-05, `deliver_inapplicable_warnings` in `src/sshgw.rs`).
Stesso trattamento per `max-conns=` su vhost/secret provider e per `basic-auth=`/
`webserver-log=` su secret provider — nessuno di questi è applicato lì.

> **⚠️ Vale sempre la regola di §6.4a: mai `-N`.** Con `-N` il comando `exec` non viene MAI
> inviato (nessun canale sessione si apre affatto), quindi `https=on`/`force-https=on`
> restano ai default **senza alcun avviso visibile**. Ricontrollare sempre i parametri
> applicati nel banner di stato (§6.11) o nella dashboard admin (§7).

```bash
ssh -i id_ed25519_bore -p 7835 -f -R 9443:localhost:8080 localhost -- 'https=on'
curl -k https://localhost:9443/
hello
```

Senza `https=on` (o senza certificato server), la porta resta TCP semplice — nessuna
differenza dal comportamento pre-esistente. `force-https=on` (richiede `https=on` sulla
stessa richiesta) redirige le richieste HTTP semplici:

```bash
ssh -i id_ed25519_bore -p 7835 -f -R 9444:localhost:8080 localhost -- 'https=on force-https=on'
curl -i http://localhost:9444/
HTTP/1.1 308 Permanent Redirect
Location: https://localhost:9444/
```

`force-https=on` senza `https=on` è disabilitato con un warning esplicito sul canale
(`force-https: requires https=on; ignoring force-https for this tunnel`), mai applicato in
silenzio né rifiutato. Un token malformato (es. `https:on` invece di `https=on`, `:` al
posto di `=`) produce a sua volta un warning esplicito (`malformed parameter "https:on"
(expected key=value); ignored`) invece di essere scartato senza traccia. Copertura test:
`t_ssh_pub4_https_terminates_tls` / `t_ssh_pub5_force_https_redirects_plain_http` /
`t_ssh_pub6_zombie_port_on_ungraceful_disconnect` /
`params_malformed_token_warns_not_silently_dropped` in `tests/ssh_gateway_test.rs` /
`src/sshgw.rs`.

### 6.11 Banner di stato del tunnel (verificato)

Una volta stabilito il forward, il gateway scrive un report leggibile sul canale sessione —
lo stesso canale che, senza `-N` (§6.4a), OpenSSH apre di default per una shell interattiva
e che il gateway ora tiene aperto invece di rifiutarlo. Ogni riga riporta un fatto noto
**lato server**: mai l'host:porta locale del `-R`/`-L` del client, che il protocollo SSH non
trasmette mai al server (RFC4254 §7: `tcpip-forward`/`direct-tcpip`/`forwarded-tcpip` non
hanno un campo per la destinazione locale — è puro stato client-side). Il valore reale può
richiedere qualche secondo (registrazione admin + risoluzione parametri via `PARAMS_GRACE`),
non è instantaneo.

**VHOST** (`vhost_info_banner`, `src/sshgw.rs`):
```
Vhost tunnel established
  Public URL:       http://mysub.bore.example.com
  Mode:             HTTP only
  Identity:         laptop
  Notes:            (none)
  Basic-auth:       disabled
  Webserver-log:    disabled
  Max-conns:        n/a for vhost (server-wide --max-conns applies; no per-tunnel cap)
  Request headers:  (none)
  Response headers: (none)
```
`Mode` riflette `resolve_mode` (§5.6): `HTTP only` / `HTTPS only` / `HTTP + HTTPS (no
redirect)` / `HTTPS (HTTP redirects to HTTPS)`. `Max-conns` è sempre "n/a" per vhost: il cap
per-tunnel non esiste su questo path (solo `--max-conns` globale del server si applica),
esattamente come per il client nativo — non una lacuna SSH-specifica. `Request/Response
headers` mostra il conteggio e i NOMI (mai i valori) degli header default configurati via
`--vhost-default-headers`/`--vhost-default-response-headers` o via reservation — un modo
sintetico per verificare che siano stati applicati senza dover ispezionare l'admin API.

**PUBLIC** (`public_info_banner`):
```
Public tunnel established
  Public port:      9443
  Identity:         laptop
  Notes:            (none)
  Max-conns:        1024 (default)
  Basic-auth:       disabled
  HTTPS:            enabled
  Force-HTTPS:      enabled
  Webserver-log:    disabled
```
`Max-conns` riporta anche la provenienza: `(default)` se nessuno l'ha richiesto, `(key
policy)` se vinta dal `permit=`/`max-conns=` della chiave in authorized_keys, `(requested)`
se arrivata via `exec`/env (le due non sono più distinguibili una volta risolte da
`parse_params`, quindi collassano nella stessa etichetta).

**SECRET provider** (`secret_provider_info_banner`) — include il comando esatto per il
lato consumer. Di default host/porta sono placeholder espliciti invece di un valore
indovinato: il gateway non può sapere con certezza il proprio hostname pubblicamente
raggiungibile (un front proxy riscrive la porta, SSH non ha un equivalente di Host/SNI),
e sbagliarlo sarebbe peggio che essere onesti sul non saperlo. Con
`--ssh-advertise-address` + `--ssh-advertise-port` (env `BORE_SSH_ADVERTISE_ADDRESS` /
`BORE_SSH_ADVERTISE_PORT`) l'operatore dichiara l'endpoint pubblico e il comando esce
pronto da copiare; i due flag sono indipendenti — quello non dichiarato resta placeholder:
```
Secret provider tunnel established
  Secret ID:        tcp-secret-id
  Identity:         laptop
  Notes:            (none)
  Max-conns:        n/a for secret provider (not enforced per-tunnel)
  Basic-auth:       n/a for secret provider (opaque TCP, no HTTP layer)

Consumer command (run on the other side, same host/port you used here):
  ssh -T -p <same-port> -L <local-port>:secret/tcp-secret-id:1 <same-host>
```
Con `--ssh-advertise-address bore.example.com --ssh-advertise-port 443`:
```
Consumer command (run on the other side):
  ssh -T -p 443 -L <local-port>:secret/tcp-secret-id:1 bore.example.com
```

**SECRET consumer** (`secret_consumer_info_banner`) — mostrato **una volta per sessione**
(al primo canale `direct-tcpip`), non una volta per connessione proxata (D11 parity, stessa
regola del conteggio riga-admin unica per `--carriers`):
```
Attached to secret 'tcp-secret-id'
  Secret ID:        tcp-secret-id
  Identity:         laptop
  Notes:            (none)
  Provider identity: laptop
```
`Provider identity` mostra `(unknown — provider may be a native bore client)` quando il
provider non è una sessione SSH di questo gateway (es. client `bore` nativo, o provider su
un altro server) — il consumer funziona comunque, è solo un dettaglio diagnostico best-effort
non sempre disponibile.

Copertura test: `t_ssh_banner_vhost_no_n_survives_and_reports` /
`t_ssh_banner_public_no_n_survives_and_reports` /
`t_ssh_banner_public_https_reports_enabled` /
`t_ssh_banner_secret_provider_no_n_survives_and_reports` /
`t_ssh_banner_secret_consumer_fires_once` / `t_ssh_nokill_zero_bare_interactive_still_rejected`
in `tests/ssh_gateway_test.rs`.

### 6.12 Messaggi client innocui

**PTY allocation request failed on channel 0**

Questo messaggio è stampato dal client OpenSSH quando auto-richiede un PTY interattivo
(qualunque invocazione `ssh`/`autossh` senza `-T`). Il gateway non è una shell, quindi
rifiuta la richiesta PTY (la funzione `pty_request` in `src/sshgw.rs:1460` ritorna
`channel_failure`). **Il forward `-R`/`-L` corre su un canale separato e NON è affetto**
— il tunnel funziona normalmente.

Raccomandazione: passa `-T` al client SSH/autossh per silenziarla:

```bash
ssh -T -p 443 -R vhost/app:0:localhost:5000 bore.example.com
autossh -M0 -T -p 443 -R vhost/app:0:localhost:5000 bore.example.com
```

Vale anche per l'asse opposto: **non usare mai `-N`** (§6.4a). `-N` salta interamente
il canale sessione, quindi il client non riceve neppure il banner di stato del tunnel
(§6.11) né eventuali avvisi di parametri inapplicabili — il terminale rimane muto.

**Allocated port N for remote forward to ...**

Questo è il placeholder RFC4254 stampato da OpenSSH per un forward vhost o secret provider
(`-R <label>:0:...`). Poiché vhost/secret non hanno una vera porta TCP in ascolto (il
routing è per nome, non per porta pubblica), il server risponde con un port number placeholder
(solitamente `1`). È puramente cosmético, ignorare.

### 6.13 Concorrenza: più client sullo stesso tunnel (flow-control per-canale)

**Invariante:** un client lento non deve MAI bloccare gli altri client dello stesso
tunnel. Ogni connessione proxata (ogni browser/visitatore) è un canale SSH separato
multiplexato sull'unica connessione TCP client↔gateway; il flow-control agisce **per
canale**, quindi un consumer lento rallenta solo la propria origine, non gli altri.

**Bug storico (risolto).** `russh` upstream inoltrava ogni `CHANNEL_DATA` in ingresso
alla coda del suo canale con un `send().await` **bloccante** dentro l'unico loop di
lettura della sessione, e ricaricava la finestra SSH **alla ricezione** (non al consumo).
Un consumer lento o in pausa — tipicamente **un browser che bufferizza un video** e per
qualche secondo smette di leggere il socket — riempiva la coda del suo canale e
**parcheggiava l'intera connessione**: ogni altro canale (ogni altro browser sullo stesso
tunnel) restava fermo finché il primo non si sbloccava o chiudeva. Sintomo sul campo: un
secondo browser sullo stesso link resta su "caricamento" finché non si chiude il primo.

**Correzione.** `bore` incorpora una copia di `russh` 0.66.2 con la patch upstream
[`Eugeny/russh#730`](https://github.com/Eugeny/russh/pull/730) (mai unita a monte, quindi
la portiamo noi): la consegna al canale usa `try_send` non bloccante con un backlog
per-canale limitato, e il `WINDOW_ADJUST` viene **trattenuto finché l'applicazione non
consuma davvero** i byte. Così un canale in stallo esaurisce la propria finestra SSH e la
sua origine si auto-rallenta, mentre il loop resta vivo per tutti gli altri canali e per i
keepalive. Nessun byte perso, nessuna connessione chiusa a forza: solo backpressure, come
fa il server OpenSSH stesso. Dettagli e istruzioni di ri-applicazione in
`crates/russh/HOL_FIX.md`.

**Ambito.** Vale per tunnel SSH **public, vhost, secret e jump** (condividono lo stesso canale
`russh`). I path nativi di `bore` (yamux TCP, QUIC/UDP) non erano affetti (hanno già
flow-control per-stream). Guardie di regressione: `t_ssh_hol1_slow_consumer_does_not_block_peers`
(`tests/ssh_gateway_test.rs`, client `ssh` reale) e `T-SSH-HOL-PUB`/`-VHOST`/`-SECRET`
(`scripts/ssh_gateway_test.sh`, netns rete reale).

### 6.14 `backend-tls=on` su tunnel vhost (backend HTTPS locale)

Di default un forward vhost invia HTTP in chiaro al backend locale, quindi un servizio che
parla solo HTTPS (un dev server con certificato self-signed su `https://localhost:3005`)
resetterebbe la connessione. Il param `backend-tls=on` istruisce il gateway a stabilire una
sessione TLS **verso il backend** (il server bore è il client TLS), decifrando la risposta
così che routing per subdomain e header injection continuino a funzionare — stesso
meccanismo di `bore vhost --backend-tls` nativo (il tratto SSH resta un byte-pipe opaco).

```bash
# Backend HTTPS self-signed su localhost:3005 esposto come sub.bore.example.com
ssh -p 7835 -R vhost/sub:0:localhost:3005 bore.example.com -- 'backend-tls=on'

# SNI esplicito verso il backend
ssh -p 7835 -R vhost/sub:0:localhost:3005 bore.example.com -- 'backend-tls=on backend-tls-sni=app.internal'
```

`backend-tls-sni=<name>` imposta l'SNI/hostname inviato al backend (default `localhost`);
ha effetto solo con `backend-tls=on`. Il banner di stato del tunnel (§6.11) riporta
`Backend: TLS (certificate verification disabled)` quando attivo.

> **Sicurezza:** la verifica del certificato del backend è **volutamente disabilitata**
> (qualsiasi certificato è accettato). È sicuro per un backend locale fidato su `localhost`,
> l'uso previsto. Il pinning/CA-validation del tratto backend non è ancora supportato.

`backend-tls`/`backend-tls-sni` su un forward **public** o **secret** non ha significato
(sono passthrough TCP opachi / senza frontend vhost) e produce un warning esplicito sul
canale (`backend-tls: not applicable to public tunnels; ignoring`), mai silenzio (I-SSH8).
`-N` resta sconsigliato (§6.4a): nessun canale sessione → nessun banner né warning visibile.
Copertura test: `parse_params_backend_tls_on`/`_default_off` (`src/sshgw.rs`),
`t_ssh_vbt3_backend_tls_forward_serves_https_backend`,
`t_ssh_vbt_backend_tls_inapplicable_to_public_warns`,
`t_ssh_warn_all_params_inapplicable_to_secret_provider` (`tests/ssh_gateway_test.rs`).

### 6.15 SSH jump host (`jump/` e ProxyJump)

Abilitazione server:

```bash
bore server --ssh-gateway \
  --udp --vhost-quic-port 443 \
  --ssh-jump-base-domain ssh.bore.example.com \
  --ssh-host-key-file /etc/bore/ssh/host_key.pem \
  --ssh-authorized-keys-dir /etc/bore/ssh/authorized_keys.d
```

Un provider OpenSSH puro registra un target TCP/SSH con grammatica esplicita:

```bash
ssh -T -p 443 -o ExitOnForwardFailure=yes \
  -R 'jump/vm-test-01:22:localhost:22' \
  vm-provider@bore.example.com -- 'notes="VM eu-south-1"'
```

Il basename del file con la chiave pubblica deve essere `vm-provider` (o
`vm-provider.pub`), oppure il file password deve contenere una riga
`vm-provider:$argon2id$...`. Il confronto è esatto e case-sensitive. Questa regola vale
solo per publish/connect jump; non modifica l'autenticazione dei modi preesistenti. Non
esiste un file ACL jump separato.

Lo stesso username può rimpiazzare una propria registrazione dopo una riconnessione; un
altro username e un provider bore nativo vengono rifiutati. `udp=` e `carriers=` non si
applicano al provider OpenSSH e generano un avviso. Il classico
`ssh -R 22:localhost:22 ...` resta un public forward e non entra nel registry jump.

Il provider alternativo usa il binario bore e il secret HMAC corrente:

```bash
bore sshjhost localhost:22 --subdomain vm-test-01 \
  --to https://bore.example.com --secret "$BORE_SECRET" \
  --carriers 4 --udp --auto-reconnect
```

Connessione operatore:

```bash
ssh -J fabio@bore.example.com:443 ubuntu@vm-test-01.ssh.bore.example.com
ssh -p 2222 -J fabio@bore.example.com:443 admin@legacy.ssh.bore.example.com
```

Il gateway autentica `fabio`; il vero `sshd` target autentica separatamente `ubuntu` o
`admin` con la normale chiave/password interna. Non serve agent forwarding. Con
`bore sshjhost --udp` il provider nativo apre N connessioni QUIC indipendenti verso il
medesimo endpoint `--vhost-quic-port` già usato da vhost/public; chiavi `jump:<alias>`
separano i pool. Ogni sessione usa un solo stream bidi. Nessun STUN/hole-punch: il provider
diala il server pubblico. I carrier TCP restano caldi; assenza/errore QUIC fa fallback
immediato della stessa sessione, mentre il client rinnova solo il deficit. Il provider
OpenSSH puro resta TCP-only. Configurazione Compose, tabella completa dei flag e chiavi:
[SSH jump hosts](../../README.md#ssh-jump-hosts) del README, fonte operativa primaria.

Ogni alias applica il proprio `max-conns`; l'apertura verso il provider ha timeout 15 s e
failover sugli altri carrier vivi. Permit, contatore connessioni e riga admin sono RAII:
timeout, cancellazione e morte del provider non lasciano capacità o righe zombie. Il
registry resta first-wins per provider nativi; solo un provider OpenSSH con lo stesso
username esatto può fare takeover della propria registrazione.

La dashboard espone un pannello **Jump Hosts** dedicato, alimentato da
`/admin/api/v1/ssh-jump`, con alias/hostname, peer, tipo provider, target locale, carrier
TCP/direct, aperture/fallback, limiti, uptime e byte relay/direct. Username classici e credenziali non sono serializzati.
La config sanitizzata riporta namespace, requisito di classic auth e porta QUIC prevista.

I log strutturati `allow`/`deny`/`open`/`close` includono peer esterno, principal operatore,
alias, porta, tipo/classe proprietario e path selezionato. Il client riceve errori generici;
la policy dettagliata resta server-side e i mismatch ripetuti di username sono campionati.
