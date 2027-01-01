# Il server bore di produzione, da ricostruire

Com'è fatto il server in produzione al **2027-01-01** (bore 2.2.1), con tutto ciò che serve per
rifarlo uguale su un'altra macchina: sistema, file, firewall, client, controlli, e il perché delle
scelte che non si capiscono da sole.

**Come leggerlo.** Il repository è pubblico: indirizzi, domini, nomi dei siti e segreti sono
sostituiti da segnaposto come `<BASE_DOMAIN>` (§1). I valori veri di oggi sono in
`deploy-prod-bore.private.md`, che non è nel repository: sta nella cartella `app` del server e, sul
PC di chi amministra, accanto a questo file (git lo ignora). I segreti non sono scritti neanche lì.

**I blocchi che iniziano con `# nome-del-file` sono i file**, completi. [`render.py`](render.py) li
estrae e mette i valori al posto dei segnaposto:

```bash
python3 docs/deploy/render.py --values docs/deploy/deploy-prod-bore.private.md --out /tmp/bore-new
```

Crea `/tmp/bore-new/app/` (la cartella del compose) e `/tmp/bore-new/root/` (i file di `/etc`), e
dice quali valori mancano ancora.

**Verificato il 2026-12-31:** i file estratti sono identici, valore per valore, a quelli in
produzione; e seguendo questa guida su una macchina vuota, con altri valori, il server è partito e ha
superato i controlli del §13. Se cambi qualcosa in produzione, cambialo anche qui.

## Indice

1. [I valori da decidere](#1-i-valori-da-decidere)
2. [Com'è fatto](#2-comè-fatto)
3. [La macchina](#3-la-macchina)
4. [DNS e porte](#4-dns-e-porte)
5. [Il sistema](#5-il-sistema)
6. [La cartella](#6-la-cartella)
7. [I segreti e le chiavi](#7-i-segreti-e-le-chiavi)
8. [Il certificato](#8-il-certificato)
9. [`compose.yml`](#9-composeyml)
10. [`config.yml`: i siti](#10-configyml-i-siti)
11. [Il firewall](#11-il-firewall)
12. [Il raccoglitore dei dati](#12-il-raccoglitore-dei-dati)
13. [Avviare e controllare](#13-avviare-e-controllare)
14. [I client](#14-i-client)
15. [Ogni giorno: aggiornare, tornare indietro, salvare](#15-ogni-giorno-aggiornare-tornare-indietro-salvare)
16. [Trappole già incontrate](#16-trappole-già-incontrate)
17. [Che cosa c'è sulla macchina e non serve](#17-che-cosa-cè-sulla-macchina-e-non-serve)
18. [Ricostruirlo altrove: la lista](#18-ricostruirlo-altrove-la-lista)

---

## 1. I valori da decidere

| Segnaposto | Che cos'è | Esempio |
|---|---|---|
| `<SERVER_IP>` | l'indirizzo pubblico della macchina di bore | `203.0.113.10` |
| `<VM_2_IP>`, `<VM_3_IP>` | le altre due VM da cui partono tunnel | `203.0.113.20` |
| `<BASE_DOMAIN>` | il dominio: i siti sono `nome.<BASE_DOMAIN>` | `bore.tuodominio.it` |
| `<COUNTRY>` | l'unico paese da cui si entra | `IT` |
| `<SITO_VIDEO>` | sottodominio del convertitore video | `video` |
| `<SITO_FILE>` | sottodominio di dufs (file, WebDAV) | `file` |
| `<SITO_NOTE>` | sottodominio di Joplin Server | `note` |
| `<SITO_RUSTDESK>` | sottodominio del server RustDesk | `desk` |
| `<SITO_CLOUD>` | sottodominio di Seafile | `cloud` |
| `<BORE_SECRET>` | **segreto**: la parola d'ordine dei client bore | §7 |
| `<BORE_ADMIN_TOKEN>` | **segreto**: il token della console, almeno 32 caratteri | §7 |
| `<FAST_LINK_AUTH>` | **segreto**: `UTENTE:PASSWORD` per caricare con i link veloci | §7 |

## 2. Com'è fatto

```text
                         Internet
                            │
        tcp 443 ────────────┤ REDIRECT del kernel (bore-443-redirect.service)
        tcp 7835 ───────────┤
        tcp 80, 30000-30050 ┤
        udp 443, 7835, 7836 ┤
                            ▼
   ┌───────────────── la macchina (rete dell'host) ─────────────────┐
   │  bore-server            legge ./firewall, scrive ./firewall-log │
   │  bore-firewall-update   aggiorna paesi e liste in ./firewall    │
   │  bore-firewall-monitor  conserva 60 giorni di dati, senza rete  │
   └────────────────────────────────────────────────────────────────┘
        ▲                  ▲                       ▲
        │ client bore      │ client bore           │ client bore o ssh
   altre due VM      container sulla stessa VM    casa, dall'Italia
```

Una porta sola, la **7835**, serve tutto ciò che è TLS: client bore, client SSH, siti in `https`,
console, link veloci e web transfer. La 443 è la stessa porta: il kernel la devia lì.

| Container | Immagine | Rete | Utente | Memoria al massimo |
|---|---|---|---|---|
| `bore-server` | `ghcr.io/manprint/bore:v2.2.1` | host | root, con due sole capability | 768 MB |
| `bore-firewall-update` | la stessa | bridge | 1000 | 128 MB |
| `bore-firewall-monitor` | `python:3.14-alpine`, fissata per digest | nessuna | 1000 | 128 MB |

## 3. La macchina

| | In produzione |
|---|---|
| Fornitore | IONOS Cloud, VM x86-64 (data center di Niederlauterbach, Francia) |
| CPU, memoria, disco | 2 vCPU, 1,8 GB di RAM con 2 GB di swap (`/swapfile`), 77 GB |
| Sistema | Ubuntu 24.04 LTS, kernel 6.8, fuso orario UTC, ora sincronizzata |
| Docker | Docker CE 29.10 con Compose 5.8, dal repository `download.docker.com` |
| Utente | `ubuntu` (uid 1000), nei gruppi `docker` e `sudo` |
| SSH della macchina | porta 22, solo con chiave (`PasswordAuthentication no`) |
| Aggiornamenti | `unattended-upgrades` attivo |

bore da solo, con il traffico di oggi, usa 60–100 MB: la memoria serve soprattutto a Seafile, che sta
sulla stessa macchina. **L'utente del compose deve avere uid 1000**: i due container di servizio girano così.

## 4. DNS e porte

Record del dominio, verso `<SERVER_IP>` e **senza proxy** (su Cloudflare: *DNS only*, nuvola grigia):

| Nome | Tipo | A che cosa serve |
|---|---|---|
| `<BASE_DOMAIN>` | A | console, client bore e SSH, web transfer |
| `*.<BASE_DOMAIN>` | A | i siti e `fast.<BASE_DOMAIN>` |
| `*.ssh.<BASE_DOMAIN>` | A | i jump host SSH, `alias.ssh.<BASE_DOMAIN>` |

Se il fornitore ha un firewall davanti alla macchina, queste porte vanno aperte lì:

| Porta | Per che cosa |
|---|---|
| tcp 22 | SSH della macchina (non passa da bore, e le sue regole non la proteggono) |
| tcp 80 | rinvio a `https` |
| tcp 443 | tutto ciò che è TLS, deviato sulla 7835 |
| tcp 7835 | la porta di controllo, anche senza deviazione |
| udp 443 | QUIC: il tratto diretto di siti e tunnel con `--udp` |
| udp 7835, 7836 | STUN: servono ai client per trovare il proprio indirizzo |
| tcp 30000-30050 | le porte pubbliche dei tunnel `bore local` |

Sulla macchina `ufw` è spento: filtrano bore e `bore-connlimit.service`.

## 5. Il sistema

**Rete.** Con la rete dell'host questi valori non si possono dare al container: stanno sulla
macchina. In produzione sono divisi in due file per ragioni storiche (`99-bore-udp.conf` e
`99-rfw-tunnel.conf`), con gli stessi valori.

```ini
# /etc/sysctl.d/99-bore.conf
# Socket UDP di QUIC: bore chiede 16 MiB, e il kernel taglia a questi massimi
net.core.rmem_max=16777216
net.core.wmem_max=16777216
net.core.rmem_default=8388608
net.core.wmem_default=8388608
# Una sola connessione TCP non deve fermarsi a 4-6 MiB / RTT
net.ipv4.tcp_rmem=4096 131072 16777216
net.ipv4.tcp_wmem=4096 65536 16777216
net.ipv4.tcp_slow_start_after_idle=0
# Con perdite (WiFi, cellulare) una connessione rende molto più che con cubic
net.ipv4.tcp_congestion_control=bbr
```

```ini
# /etc/modules-load.d/bbr.conf
tcp_bbr
```

**La prima raffica.** Una connessione TCP nuova manda 10 segmenti e poi aspetta un giro di rete. Con
30 una pagina arriva un giro prima: 100 KB a 35 ms in 122 ms invece di 184 (misura del 2027-01-01).
Conta solo per le connessioni nuove, non per la banda. La cartella porta il nome del file di
netplan: `networkctl status <interfaccia>` lo dice alla riga `Network File`.

```ini
# /etc/systemd/network/10-netplan-all-en.network.d/bore-initcwnd.conf
# First burst of a new TCP connection: 30 segments instead of 10. Measured 2027-01-01 at 35 ms:
# a new visitor gets 100 KB in 122 ms instead of 184. Runtime: ip route show default
[DHCPv4]
InitialCongestionWindow=30
```

Vale dal riavvio della macchina. Subito, senza toccare la rete: `ip route show default`, poi
`sudo ip route prepend <quella riga> initcwnd 30`. Fino al riavvio le rotte possono essere due, con
quella giusta per prima.

**La 443.** In host mode Docker non pubblica porte, quindi la deviazione la fa il kernel. Vale solo
per i pacchetti diretti alla macchina, mai per quelli dei container verso altri server.

```ini
# /etc/systemd/system/bore-443-redirect.service
[Unit]
Description=bore: redirect tcp/443 to the bore control port 7835 (host-network replacement of the Docker 443:7835 port mapping)
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
RemainAfterExit=yes
# Only packets addressed to this host's own addresses (never forwarded container traffic to remote :443).
ExecStart=/usr/sbin/iptables -w -t nat -A PREROUTING -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835
ExecStart=/usr/sbin/iptables -w -t nat -A OUTPUT -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835
ExecStop=/usr/sbin/iptables -w -t nat -D PREROUTING -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835
ExecStop=/usr/sbin/iptables -w -t nat -D OUTPUT -p tcp -m addrtype --dst-type LOCAL --dport 443 -j REDIRECT --to-ports 7835

[Install]
WantedBy=multi-user.target
```

**Un indirizzo non può aprire più di 200 connessioni insieme**, contate dal kernel prima che bore
le veda.

```ini
# /etc/systemd/system/bore-connlimit.service
[Unit]
Description=bore: max 200 concurrent connections per source IP on tcp/80 and the control port (443 is redirected there)
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/sbin/iptables -w -I INPUT -p tcp --syn -m multiport --dports 80,7835 -m connlimit --connlimit-above 200 --connlimit-mask 32 -j REJECT --reject-with tcp-reset
ExecStop=/usr/sbin/iptables -w -D INPUT -p tcp --syn -m multiport --dports 80,7835 -m connlimit --connlimit-above 200 --connlimit-mask 32 -j REJECT --reject-with tcp-reset

[Install]
WantedBy=multi-user.target
```

```bash
sudo cp -r /tmp/bore-new/root/etc/. /etc/
sudo modprobe tcp_bbr && sudo sysctl --system
sudo systemctl daemon-reload && sudo systemctl enable --now bore-443-redirect bore-connlimit
```

## 6. La cartella

`~/docker/bore/app`, di `ubuntu`:

| | Che cos'è | Si salva? |
|---|---|---|
| `compose.yml` | §9; contiene i segreti | sì |
| `config.yml` | §10 | sì |
| `certs/fullchain.pem`, `certs/privkey.pem` (600) | §8 | si rifanno |
| `ssh/host_key.pem` (root, 600) | l'identità del gateway SSH, §7 | **sì** |
| `ssh/authorized_keys.d/*.pub` | chi entra via SSH, §7 | sì |
| `firewall/` | §11; paesi e liste li scarica `bore-firewall-update` | i `.yml` |
| `firewall-log/` | eventi, visitatori, ban, un anno di totali, le ultime 24 ore dei grafici di Metrics (`last-day.json`) | se si vogliono tenere |
| `firewall-monitor/monitor.py`, `firewall-monitor/data/` | §12 | `data/`, se si vuole |
| `logs/` | log di accesso dei siti e delle porte: 5 file da 50 MB per ciascuno | no |

```bash
mkdir -p ~/docker/bore/app && cd ~/docker/bore/app
cp -r /tmp/bore-new/app/. .
mkdir -p certs ssh/authorized_keys.d logs firewall-log firewall-monitor/data
```

## 7. I segreti e le chiavi

Tre segreti, scritti in `compose.yml`:

```bash
openssl rand -hex 32                      # BORE_SECRET: lo stesso su ogni client
openssl rand -hex 32                      # BORE_ADMIN_TOKEN: per la console
echo "upload:$(openssl rand -hex 16)"     # FAST_LINK_AUTH: per curl -u … -T
```

Per **spostare** il server si riusano quelli di prima (si leggono nel `compose.yml` vecchio): i
client restano come sono. Con un `BORE_SECRET` nuovo vanno aggiornati tutti.

**Il gateway SSH** ha una sua chiave, che è l'identità mostrata ai client. Copiala dal server
vecchio, o i client si lamenteranno che è cambiata; per un server nuovo:

```bash
sudo ssh-keygen -q -t ed25519 -N '' -C '' -f ssh/host_key.pem && sudo rm ssh/host_key.pem.pub
sudo chmod 600 ssh/host_key.pem
```

Chi può entrare sta in `ssh/authorized_keys.d/`: un file `.pub` per persona, qualunque nome. Si
entra solo con la chiave: nessuna password è configurata.

## 8. Il certificato

Serve un certificato per `<BASE_DOMAIN>` e `*.<BASE_DOMAIN>`, in `certs/fullchain.pem` e
`certs/privkey.pem`. Senza, il server non parte; scaduto, cadono i siti **e** i client.

In produzione è di Let's Encrypt, ottenuto con certbot e la verifica DNS di Cloudflare (l'unica che
dà un certificato con l'asterisco), dalla cartella `~/docker/bore/certbot`: `creds.ini` ha il token
di Cloudflare, `create.sh` lo chiede la prima volta, `renew.sh` lo rinnova. **Il rinnovo è a mano,
lo fa chi amministra**: nessun cron lo fa. Dura 90 giorni.

```bash
cd ~/docker/bore/certbot && ./renew.sh
L=etc-lets/live/<BASE_DOMAIN>
cp -L $L/fullchain.pem $L/privkey.pem ~/docker/bore/app/certs/ && chmod 600 ~/docker/bore/app/certs/privkey.pem
```

bore prende il certificato nuovo da solo, senza riavvio. Per controllare quale sta usando:

```bash
echo | openssl s_client -connect <BASE_DOMAIN>:443 -servername <BASE_DOMAIN> 2>/dev/null | openssl x509 -noout -enddate
```

## 9. `compose.yml`

```yaml
# app/compose.yml
services:
  bore-server:
    image: ${BORE_IMAGE:-ghcr.io/manprint/bore:v2.2.1}
    pull_policy: always
    container_name: bore-server
    command: ["server"]
    restart: always
    user: 0:0
    cap_drop: ["ALL"]
    cap_add: ["NET_BIND_SERVICE", "DAC_OVERRIDE"]
    security_opt: ["no-new-privileges:true"]
    read_only: true
    mem_limit: 768m
    ulimits:
      nofile:
        soft: 65536
        hard: 65536
    network_mode: host
    logging:
      driver: json-file
      options: { max-size: "50m", max-file: "3" }
    environment:
      - BORE_SECRET=<BORE_SECRET>
      - BORE_CONTROL_PORT=7835
      - BORE_MIN_PORT=30000
      - BORE_MAX_PORT=30050
      - BORE_MAX_CONNS=1024
      - BORE_MAX_CONNS_PER_TUNNEL=256
      - BORE_MAX_CONNS_PER_IP=200
      - BORE_BIND_DOMAIN=<BASE_DOMAIN>
      - BORE_ADMIN_TOKEN=<BORE_ADMIN_TOKEN>
      - BORE_CERT_FILE=/certs/fullchain.pem
      - BORE_KEY_FILE=/certs/privkey.pem
      - BORE_REQUIRE_TLS=true
      - BORE_UDP=true
      - BORE_STUN_ALT_PORT=7836
      - BORE_MAX_CARRIERS=8
      - BORE_UDP_MAX_STREAMS=4096
      - BORE_UDP_MEMORY_BUDGET=512MiB
      - BORE_FIREWALL_DIR=/firewall
      - BORE_FIREWALL_LOG=/firewall-log
      - BORE_VHOST_CONFIG=/config.yml
      - BORE_VHOST_BASE_DOMAIN=<BASE_DOMAIN>
      - BORE_VHOST_MODE=redirect-https
      - BORE_VHOST_HTTP_PORT=80
      - BORE_VHOST_HTTPS_PORT=443
      - BORE_VHOST_CERT_FILE=/certs/fullchain.pem
      - BORE_VHOST_KEY_FILE=/certs/privkey.pem
      - BORE_VHOST_QUIC_PORT=443
      - BORE_CONTROL_HSTS=max-age=31536000; includeSubDomains
      - BORE_VPN=true
      - BORE_VPN_POOL=10.99.0.0/16
      - BORE_VPN_MAX_LINKS=32
      - BORE_WEBSERVER_LOG=/logs
      - BORE_WEBSERVER_LOG_MAX_FILES=5
      - BORE_WEBSERVER_LOG_MAX_FILE_SIZE=50
      - BORE_WEB_TRANSFER_BASE_URL=https://<BASE_DOMAIN>/
      - BORE_SSH_GATEWAY=true
      - BORE_SSH_HOST_KEY_FILE=/etc/bore/ssh/host_key.pem
      - BORE_SSH_AUTHORIZED_KEYS_DIR=/etc/bore/ssh/authorized_keys.d
      - BORE_SSH_ADVERTISE_ADDRESS=<BASE_DOMAIN>
      - BORE_SSH_ADVERTISE_PORT=443
      - BORE_SSH_JUMP_BASE_DOMAIN=ssh.<BASE_DOMAIN>
      - BORE_FAST_LINK_TRANSFER_ENABLED=true
      - BORE_FAST_LINK_TRANSFER_VHOST=fast.<BASE_DOMAIN>
      - BORE_FAST_LINK_TRANSFER_AUTH=<FAST_LINK_AUTH>
    volumes:
      - ./certs:/certs:ro
      - ./config.yml:/config.yml:ro
      - ./logs:/logs:rw
      - ./firewall:/firewall:ro
      - ./firewall-log:/firewall-log:rw
      - ./ssh:/etc/bore/ssh:ro

  # Tiene aggiornati paesi (DB-IP) e indirizzi malevoli (IPsum, Spamhaus, Maltrail)
  # in ./firewall: bore li prende da solo, senza riavvio. Una volta al giorno.
  bore-firewall-update:
    image: ${BORE_IMAGE:-ghcr.io/manprint/bore:v2.2.1}
    container_name: bore-firewall-update
    command: ["firewall", "update", "/firewall", "--every", "1d"]
    restart: always
    user: 1000:1000
    read_only: true
    cap_drop: ["ALL"]
    security_opt: ["no-new-privileges:true"]
    mem_limit: 128m
    logging:
      driver: json-file
      options: { max-size: "5m", max-file: "2" }
    volumes:
      - ./firewall:/firewall:rw

  # Conserva per 60 giorni ciò che il firewall registra (eventi, visitatori, ban, regole), per
  # affinare le regole. Legge soltanto, senza rete. Riassunto degli ultimi 15 giorni:
  #   docker exec bore-firewall-monitor python /app/monitor.py report --days 15
  bore-firewall-monitor:
    image: python:3.14-alpine@sha256:9d944bbbe74e157fd2489f44c5217fdf29c5edde90a11f1a99626570ae0ce193
    container_name: bore-firewall-monitor
    command: ["python", "/app/monitor.py", "run"]
    restart: always
    user: 1000:1000
    network_mode: none
    read_only: true
    cap_drop: ["ALL"]
    security_opt: ["no-new-privileges:true"]
    mem_limit: 128m
    cpus: 0.5
    pids_limit: 32
    environment:
      RETENTION_DAYS: "60"
      # Oltre questa misura toglie i giorni più vecchi, anche prima dei 60.
      MAX_MB: "300"
      # Chi è fermato da qui è messo in evidenza nel riassunto.
      HOME_COUNTRIES: "<COUNTRY>"
    healthcheck:
      test: ["CMD", "python", "/app/monitor.py", "healthy"]
      interval: 2m
      timeout: 20s
      start_period: 1m
      retries: 3
    logging:
      driver: json-file
      options: { max-size: "5m", max-file: "2" }
    volumes:
      - ./firewall-monitor/monitor.py:/app/monitor.py:ro
      - ./firewall-monitor/data:/data:rw
      - ./firewall-log:/firewall-log:ro
      - ./firewall:/firewall:ro
      - ./logs:/logs:ro
```

Perché così:

| Scelta | Perché |
|---|---|
| `network_mode: host` | misurato: con il bridge di Docker il relay rendeva 729–1005 Mbit/s invece di 1100–1475 |
| `user: 0:0` | in host mode la soglia delle porte basse è quella della macchina (1024): l'utente 1000 non può aprire 80 e 443, nemmeno con `NET_BIND_SERVICE` |
| `cap_add` | tolte tutte le altre: `NET_BIND_SERVICE` per 80 e 443, `DAC_OVERRIDE` per leggere `privkey.pem` (600) e scrivere in cartelle dell'utente 1000 |
| `mem_limit: 768m` | protegge Seafile, sulla stessa macchina |
| `nofile: 65536` | il limite deve superare `BORE_MAX_CONNS` + 512, o a finire per primi sono i descrittori, per tutti |
| `BORE_MAX_CONNS=1024` | al massimo circa 550 MB di buffer: dentro `mem_limit` |
| `…_PER_TUNNEL=256`, `…_PER_IP=200` | un sito, o un indirizzo, non può prendersi tutti i posti |
| `BORE_REQUIRE_TLS=true` | sulla porta di controllo niente in chiaro: né client bore né HTTP (308 verso `https`) |
| `BORE_MAX_CARRIERS=8` con `…_MEMORY_BUDGET=512MiB` | 8 connessioni dirette da 64 MiB. Con 16 una sola connessione scendeva da 632–683 a 435–485 Mbit/s; di più non c'è RAM. Il server lo ricorda con un avviso all'avvio: è voluto. **Sono 8 posti in tutto**, uno per ogni connessione UDP: un client con `--carriers 4` ne prende quattro, il nono va in TCP e la console dice perché. Oggi ne servono 2 |
| `BORE_STUN_ALT_PORT=7836` | fissa, così si può aprire nel firewall del fornitore |
| `BORE_CONTROL_HSTS` | i browser ricordano di usare solo `https` |
| `monitor.py` montato come file | non cambia mentre gira: dopo averlo aggiornato serve `docker compose restart bore-firewall-monitor` |

Le altre variabili, con il loro significato: [README](../../README.md) e
[`docker/docker-compose.server.yml`](../../docker/docker-compose.server.yml).

## 10. `config.yml`: i siti

```yaml
# app/config.yml
base_domain: <BASE_DOMAIN>
mode: redirect-https

# Stessi file di BORE_VHOST_CERT_FILE/KEY_FILE: il reload a caldo rilegge solo
# questo file e perderebbe i valori passati da env.
cert_file: /certs/fullchain.pem
key_file: /certs/privkey.pem

# Un header qui SOSTITUISCE quello omonimo dell'applicazione, su ogni risposta.
# "?" = solo se l'applicazione non manda già il suo: una Content-Security-Policy
# senza "?" cancellerebbe quella più severa delle app (Joplin: frame-ancestors 'none').
default_response_headers:
  "?X-Frame-Options": "SAMEORIGIN"
  Strict-Transport-Security: "max-age=31536000; includeSubDomains"
  X-Content-Type-Options: "nosniff"
  "?Referrer-Policy": "strict-origin-when-cross-origin"
  "?Permissions-Policy": "geolocation=(self), microphone=(self), camera=(self), fullscreen=(self)"
  "?Content-Security-Policy": "object-src 'self'; base-uri 'self'; frame-ancestors 'self'"

reservations: []
```

`trusted_proxies` non c'è: davanti a bore non c'è nessun proxy, e gli `X-Forwarded-For` dei
visitatori non sono creduti.

## 11. Il firewall

**La regola: si entra solo dall'Italia.** Fanno eccezione le tre VM, ma soltanto per aprire tunnel.

| Che cosa | Da dove | File |
|---|---|---|
| Console e API | Italia | `admin.yml` |
| Aprire e usare tunnel (bore e SSH) | Italia, le tre VM, i container di questa macchina | `control.yml` |
| Siti, anche quelli nuovi | Italia; il WAF blocca sui cinque siti, conta su quelli nuovi | `vhosts/*.yml` |
| Porte pubbliche, link veloci, web transfer | Italia | `ports/`, `fastlink.yml`, `webtransfer.yml` |
| Tunnel segreti, VPN, jump host | in `monitor`: chi li usa passa già da `control.yml` | `secret/`, `vpn/`, `jump/` |

Una modifica vale dopo 2 secondi, senza riavvii. Manuale completo:
[`docs/firewall/MANUALE.md`](../firewall/MANUALE.md).

```yaml
# app/firewall/lists.yml
# Le VM IONOS da cui partono tunnel (data center in Francia, al confine con la Germania)
server: [<VM_2_IP>, <SERVER_IP>, <VM_3_IP>]
# Dentro la VM di bore (<SERVER_IP>): la macchina stessa e i suoi container Docker.
# Il tunnel di <SITO_CLOUD> parte da un container, e arriva con un indirizzo 172.x
locale: [127.0.0.0/8, 172.16.0.0/12]
```

```yaml
# app/firewall/control.yml
# Chi può aprire e usare tunnel, con il client bore o con SSH: l'Italia e le tre VM IONOS.
# In vigore dal 2026-12-30. Per tornare a osservare soltanto, aggiungi: mode: monitor
allow: [country:<COUNTRY>, list:server, list:locale]
ban: { after: 5, within: 10m, for: 1h, except: [list:server, list:locale] }
```

```yaml
# app/firewall/admin.yml
# Dashboard e API di amministrazione: solo da indirizzi italiani.
# In vigore dal 2026-12-30. Per tornare a osservare soltanto, aggiungi: mode: monitor
allow: [country:<COUNTRY>]
ban: { after: 5, within: 10m, for: 1h }
```

```yaml
# app/firewall/fastlink.yml
# Link fast.: chi carica e chi scarica. Solo dall'Italia, dal 2026-12-30
allow: [country:<COUNTRY>]
```

```yaml
# app/firewall/webtransfer.yml
# Stanze del web transfer. Solo dall'Italia, dal 2026-12-30
allow: [country:<COUNTRY>]
```

```yaml
# app/firewall/ports/_default.yml
# Porte pubbliche dei tunnel (30000-30050). Solo dall'Italia, dal 2026-12-30
allow: [country:<COUNTRY>]
```

```yaml
# app/firewall/secret/_default.yml
# Tutto ciò che in questa cartella non ha un file suo
mode: monitor
allow: [country:IT, country:ES, private, list:server]
```

```yaml
# app/firewall/vpn/_default.yml
# Tutto ciò che in questa cartella non ha un file suo
mode: monitor
allow: [country:IT, country:ES, private, list:server]
```

```yaml
# app/firewall/jump/_default.yml
# Tutto ciò che in questa cartella non ha un file suo
mode: monitor
allow: [country:IT, country:ES, private, list:server]
```

**I siti.** Un file **sostituisce** `_default.yml`, non lo completa: chi aggiunge un file deve
ripetere `allow`. Dal 2027-01-01 il WAF **blocca** sui cinque siti: provato su 896.737 richieste vere di
tre mesi, non ne avrebbe fermata una onesta. Restano in `count`, finché i dati del §12 non bastano:

- le regole sul contenuto inviato (`…_BODY`), tranne che su `<SITO_RUSTDESK>`: nei giorni osservati quasi nessuno
  ha caricato file. `SizeRestrictions_BODY` ci resta sempre: fermerebbe ogni caricamento sopra 8 KB;
- `ip-reputation`: un indirizzo mobile italiano condiviso può finire in una lista;
- i nomi di file (`RestrictedExtensions_…`, `ExploitablePaths_URIPATH`) dove si tengono file qualsiasi.

```yaml
# app/firewall/vhosts/_default.yml
# Ogni sito senza un file suo: solo dall'Italia, dal 2026-12-30. Il WAF per ora conta soltanto
allow: [country:<COUNTRY>]
waf: count
```

```yaml
# app/firewall/vhosts/<SITO_VIDEO>.yml
# <SITO_VIDEO> (av1webconverter)
# Solo dall'Italia, dal 2026-12-30. Il WAF blocca dal 2027-01-01, ma sul contenuto inviato (_BODY)
# e sulla reputazione conta soltanto: mancano ancora i dati
allow: [country:<COUNTRY>]
waf:
  ip-reputation: count
  known-bad-inputs:
    action: block
    rules:
      JavaDeserializationRCE_BODY: count
      Log4JRCE_BODY: count
      ReactJSRCE_BODY: count
  core:
    action: block
    rules:
      SizeRestrictions_BODY: count
      EC2MetaDataSSRF_BODY: count
      GenericLFI_BODY: count
      GenericRFI_BODY: count
      CrossSiteScripting_BODY: count
```

```yaml
# app/firewall/vhosts/<SITO_FILE>.yml
# dufs, con WebDAV: file grandi, contenuti di ogni tipo
# Solo dall'Italia, dal 2026-12-30. Il WAF blocca dal 2027-01-01, ma sul contenuto inviato (_BODY)
# e sulla reputazione conta soltanto: mancano ancora i dati
allow: [country:<COUNTRY>]
waf:
  ip-reputation: count
  known-bad-inputs:
    action: block
    rules:
      PROPFIND_METHOD: disabled
      ExploitablePaths_URIPATH: count
      JavaDeserializationRCE_BODY: count
      Log4JRCE_BODY: count
      ReactJSRCE_BODY: count
  core:
    action: block
    rules:
      RestrictedExtensions_URIPATH: count
      RestrictedExtensions_QUERYARGUMENTS: count
      SizeRestrictions_BODY: count
      EC2MetaDataSSRF_BODY: count
      GenericLFI_BODY: count
      GenericRFI_BODY: count
      CrossSiteScripting_BODY: count
```

```yaml
# app/firewall/vhosts/<SITO_NOTE>.yml
# Joplin Server: file grandi, contenuti di ogni tipo
# Solo dall'Italia, dal 2026-12-30. Il WAF blocca dal 2027-01-01, ma sul contenuto inviato (_BODY)
# e sulla reputazione conta soltanto: mancano ancora i dati
allow: [country:<COUNTRY>]
waf:
  ip-reputation: count
  known-bad-inputs:
    action: block
    rules:
      ExploitablePaths_URIPATH: count
      JavaDeserializationRCE_BODY: count
      Log4JRCE_BODY: count
      ReactJSRCE_BODY: count
  core:
    action: block
    rules:
      RestrictedExtensions_URIPATH: count
      RestrictedExtensions_QUERYARGUMENTS: count
      SizeRestrictions_BODY: count
      EC2MetaDataSSRF_BODY: count
      GenericLFI_BODY: count
      GenericRFI_BODY: count
      CrossSiteScripting_BODY: count
```

```yaml
# app/firewall/vhosts/<SITO_RUSTDESK>.yml
# RustDesk: i client chiamano /api/heartbeat di continuo e senza User-Agent
# Solo dall'Italia, dal 2026-12-30. Il WAF blocca dal 2027-01-01, anche sul contenuto inviato: 33.000
# invii senza un falso allarme. Sulla reputazione conta soltanto: mancano ancora i dati
allow: [country:<COUNTRY>]
waf:
  ip-reputation: count
  known-bad-inputs: block
  core:
    action: block
    rules:
      NoUserAgent_HEADER: disabled
      SizeRestrictions_BODY: count
```

```yaml
# app/firewall/vhosts/<SITO_CLOUD>.yml
# Seafile: file grandi, contenuti di ogni tipo
# Solo dall'Italia, dal 2026-12-30. Il WAF blocca dal 2027-01-01, ma sul contenuto inviato (_BODY)
# e sulla reputazione conta soltanto: mancano ancora i dati
allow: [country:<COUNTRY>]
waf:
  ip-reputation: count
  known-bad-inputs:
    action: block
    rules:
      PROPFIND_METHOD: disabled
      ExploitablePaths_URIPATH: count
      JavaDeserializationRCE_BODY: count
      Log4JRCE_BODY: count
      ReactJSRCE_BODY: count
  core:
    action: block
    rules:
      RestrictedExtensions_URIPATH: count
      RestrictedExtensions_QUERYARGUMENTS: count
      SizeRestrictions_BODY: count
      EC2MetaDataSSRF_BODY: count
      GenericLFI_BODY: count
      GenericRFI_BODY: count
      CrossSiteScripting_BODY: count
```

**I dati.** `country.mmdb` e `reputation/` li scarica `bore-firewall-update` alla prima partenza;
finché non ci sono valgono quelli dentro l'immagine.

## 12. Il raccoglitore dei dati

`bore-firewall-monitor` conserva per 60 giorni eventi, visitatori, ban e ogni versione delle regole,
in `firewall-monitor/data/firewall.db`. Non ha rete, non ha token, legge soltanto.
[Manuale, §10.4](../firewall/MANUALE.md).

```bash
cp scripts/firewall/monitor.py ~/docker/bore/app/firewall-monitor/monitor.py      # da questo repository
docker exec bore-firewall-monitor python /app/monitor.py status
docker exec bore-firewall-monitor python /app/monitor.py report --days 15
```

## 13. Avviare e controllare

```bash
cd ~/docker/bore/app
docker compose config -q                                                   # il file è valido?
docker run --rm -v ./firewall:/firewall:ro ghcr.io/manprint/bore:v2.2.1 firewall check /firewall
docker compose up -d && sleep 5 && docker ps
docker logs bore-server 2>&1 | grep -E "ERROR|Error|WARN"
```

All'avvio c'è un solo avviso atteso, quello su `--udp-memory-budget` (§9).

**I mount di `bore-server` devono essere sei**: `certs`, `config.yml`, `logs`, `firewall`,
`firewall-log`, `ssh`.

```bash
docker inspect bore-server --format '{{range .Mounts}}{{.Destination}} {{end}}'
```

| Prova | Dall'Italia | Da un altro paese |
|---|---|---|
| `curl -s -o /dev/null -w '%{http_code}' https://<BASE_DOMAIN>/admin/status` | 200 | 403 |
| lo stesso su `https://nome.<BASE_DOMAIN>/` | la risposta del sito | 403 |
| `https://<BASE_DOMAIN>/transfer/` | 200 | 403 |
| `ssh-keyscan -p 443 <BASE_DOMAIN>` | la chiave del gateway | niente |
| `bore local 9 --to https://<BASE_DOMAIN>` senza segreto | `server requires authentication` | `unexpected EOF` |

Senza un indirizzo estero a disposizione:

```bash
docker exec bore-server /bore firewall check /firewall --admin --ip 8.8.8.8
docker exec bore-server /bore firewall check /firewall --control --ip <VM_2_IP>
docker exec bore-server /bore firewall check /firewall --vhost <SITO_CLOUD> --ip 8.8.8.8
```

## 14. I client

Ogni sito è un client bore, avviato dove sta l'applicazione. Le opzioni di oggi, lette dalla
console; tutti sono `client-v1.7.1` (compatibile con il server 2.2.1) e con `--auto-reconnect`:

| Sito | Applicazione | Dove gira il client | Porta sul posto | UDP |
|---|---|---|---|---|
| `<SITO_VIDEO>` | convertitore video AV1 | VM 3 | `av1webconverter:8080` | sì |
| `<SITO_RUSTDESK>` | server RustDesk | VM 2 | `host.docker.internal:8080` | sì |
| `<SITO_CLOUD>` | Seafile 13 | la macchina di bore, in Docker-in-Docker | `seafile:80` | no |
| `<SITO_FILE>` | dufs | casa | `host.docker.internal:5000` | no |
| `<SITO_NOTE>` | Joplin Server | casa | `host.docker.internal:22300` | no |

Quello di Seafile, letto dal suo compose (è il modello anche per gli altri: aggiungi `--udp` dove
serve). I compose sulle altre macchine non sono stati letti:

```yaml
  bore-seafile:
    image: ghcr.io/manprint/bore:client-v1.7.1
    pull_policy: always
    container_name: seafile-bore
    restart: always
    sysctls:
      net.ipv4.tcp_wmem: "4096 65536 16777216"
      net.ipv4.tcp_rmem: "4096 131072 16777216"
      net.ipv4.tcp_slow_start_after_idle: "0"
      net.ipv4.tcp_congestion_control: "bbr"
    environment:
      - BORE_SERVER=https://<BASE_DOMAIN>
      - BORE_SECRET=<BORE_SECRET>
    command: ["vhost", "seafile:80", "--subdomain", "<SITO_CLOUD>", "--id", "seafile-id",
              "--auto-reconnect", "--notes", "seafile", "--carriers", "0"]
```

Nella console il suo indirizzo è `172.19.0.2`, non quello pubblico: la connessione va dalla macchina
a sé stessa e non esce mai, quindi Docker non la maschera. È giusto così, ed è il motivo di
`locale` in `lists.yml`.

Con SSH, senza installare nulla: `ssh -p 443 -R nome:80:localhost:8080 <BASE_DOMAIN>`.

## 15. Ogni giorno: aggiornare, tornare indietro, salvare

**Cambiare versione di bore** (la stessa per i due container):

```bash
cd ~/docker/bore/app
docker inspect bore-server --format '{{range .Mounts}}{{.Destination}} {{end}}' > /tmp/mounts.before
sed -i 's#bore:v2.2.1#bore:v2.3.0#' compose.yml
docker compose config -q && docker compose pull -q && docker compose up -d
docker inspect bore-server --format '{{range .Mounts}}{{.Destination}} {{end}}' | diff /tmp/mounts.before - && echo mounts ok
```

I siti tornano in 5–10 secondi: i client si ricollegano da soli. Per tornare indietro si rimette la
versione di prima e si ripete `up -d`: i file del firewall e dei dati restano validi.

**Una regola:** si modifica il file in `firewall/`, poi `docker exec bore-server /bore firewall
check /firewall`. Una **VM nuova** va aggiunta a `server` in `lists.yml` prima di avviarne i tunnel.

**Se ti chiudi fuori dalla console:** entra in SSH nella macchina (porta 22) e aggiungi
`mode: monitor` in cima a `firewall/admin.yml`.

**Che cosa salvare.** L'archivio contiene i segreti: tienilo cifrato.

```bash
cd ~/docker/bore && sudo tar czf ~/bore-backup.tgz --exclude=app/logs --exclude='app/firewall/country.mmdb' \
  --exclude=app/firewall/reputation app certbot && sudo chmod 600 ~/bore-backup.tgz
```

**Spazio:** i log di Docker, dei siti e del firewall hanno tutti un massimo; il raccoglitore si ferma
a 300 MB.

## 16. Trappole già incontrate

- **Un servizio aggiunto nel punto sbagliato del compose** (2026-12-30). `bore-firewall-update` era
  stato inserito prima dell'ultima riga di `volumes` di `bore-server`, che così è passata a lui:
  la chiave SSH non era più montata. Il server già avviato non se ne accorge; si ferma alla prima
  ricreazione, **con qualunque versione**, dicendo `failed to write SSH host key`. I siti sono
  rimasti giù 1 minuto e 40 secondi. Un servizio nuovo va in fondo, e prima di `up -d` si
  confrontano i mount (§15).
- **Il firewall in `enforce` senza gli indirizzi interni** stacca i client che girano sulla stessa
  macchina: arrivano con `172.x`, non con l'indirizzo pubblico.
- **La posizione di un indirizzo non è certa.** Le tre VM sono in Francia, ma alcuni database le
  danno in Germania. Per questo sono scritte per indirizzo, non per paese.
- **`private` in un `allow` è troppo largo:** comprende anche Tailscale (`100.64.0.0/10`). Meglio le
  sole reti di Docker. Oggi chi si collega al server attraverso Tailscale è rifiutato.
- **Cinque segreti sbagliati in 10 minuti** chiudono fuori quell'indirizzo per un'ora, con tutti i
  client che stanno lì. Le VM sono esentate, casa no.
- **La cartella `firewall/` va montata intera,** mai i suoi file uno per uno: molti editor salvano
  creando un file nuovo, e il container continuerebbe a vedere quello vecchio.
- **Provare da `127.0.0.1` sulla macchina** la console o un sito dà 403: non è un indirizzo italiano.

## 17. Che cosa c'è sulla macchina e non serve

- `rfw/`: il vecchio instradatore, spento da novembre. `compose-backups/`: copie vecchie.
- Le reti Docker `app_bore`, `def` e `minivm-sish_net`: resti di prove (`app_default` invece serve a
  `bore-firewall-update`, e si crea da sola).
- Tailscale (`tailscaled`): per amministrare, non per bore.
- Seafile (`~/docker/seafile-dind`): un'applicazione, non parte di bore.
- `compose.yml` è leggibile da ogni utente della macchina e contiene i segreti: `chmod 600` è meglio.

## 18. Ricostruirlo altrove: la lista

1. Macchina con Ubuntu 24.04, Docker, un utente con uid 1000 (§3). Porte aperte dal fornitore (§4).
2. DNS verso il nuovo indirizzo, senza proxy (§4).
3. Valori: copia `deploy-prod-bore.private.md`, cambia ciò che è diverso, lancia `render.py`.
4. Sistema: sysctl e i due servizi (§5).
5. Cartella (§6), segreti e chiave del gateway (§7): dal server vecchio, o nuovi.
6. Certificato (§8).
7. `monitor.py` (§12).
8. Avvio e controlli (§13). Con il dubbio su chi arriva, parti con `mode: monitor` in `control.yml`
   e `admin.yml`, e toglilo dopo un giorno.
9. Client (§14): se dominio e segreto sono gli stessi, si ricollegano da soli appena cambia il DNS.
10. Copia aggiornata del file privato, e di questo se qualcosa è diverso.
