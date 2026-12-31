# Firewall e WAF di bore

Il **firewall** decide chi può raggiungere cosa: un sito pubblicato con `bore vhost`,
una porta pubblica, la dashboard, il server stesso. Il **WAF** guarda anche che cosa
chiedono i visitatori dei vhost, e riconosce gli attacchi più comuni.

- Si configura **solo sul server**. I client bore e SSH restano come sono, anche vecchi.
- Ogni cosa da proteggere ha un suo file in una cartella. **Ciò che non ha un file non
  ha restrizioni.** Senza la cartella, bore si comporta come se il firewall non ci fosse.
- Una modifica ai file vale dopo un paio di secondi, senza riavviare niente.
- Ogni file può cominciare in **sola osservazione**: nessuno viene fermato, e la
  dashboard mostra chi lo sarebbe stato.

> Gli esempi di questa pagina sono provati a ogni rilascio: i file sono validi e i
> comandi rispondono come è scritto. Negli esempi `203.0.113.x` è in Italia,
> `198.51.100.x` negli Stati Uniti e `192.0.2.x` in Francia.

**Indice**

1. [In cinque minuti](#1-in-cinque-minuti)
2. [La cartella](#2-la-cartella)
3. [Come si decide](#3-come-si-decide)
4. [Le chiavi di un file](#4-le-chiavi-di-un-file)
5. [Che cosa si può proteggere](#5-che-cosa-si-può-proteggere)
6. [I paesi](#6-i-paesi)
7. [Il WAF](#7-il-waf)
8. [Limiti e ban](#8-limiti-e-ban)
9. [Dietro un proxy o una CDN](#9-dietro-un-proxy-o-una-cdn)
10. [Dashboard, eventi e log](#10-dashboard-eventi-e-log)
11. [Il comando `bore firewall`](#11-il-comando-bore-firewall)
12. [Paesi e liste sempre aggiornati](#12-paesi-e-liste-sempre-aggiornati)
13. [Ricette per la produzione](#13-ricette-per-la-produzione)
14. [Se qualcosa non va](#14-se-qualcosa-non-va)
15. [Prestazioni](#15-prestazioni)
16. [Che cosa il firewall non fa](#16-che-cosa-il-firewall-non-fa)
17. [Promemoria](#17-promemoria)

---

## 1. In cinque minuti

L'obiettivo: il sito `shop` si apre solo dall'Italia, e la sua pagina `/admin` solo
dall'ufficio.

**Primo passo: i file.** Sul server, crea una cartella `firewall` con questi due file.

```yaml
# lists.yml
ufficio: [203.0.113.10]
```

```yaml
# vhosts/shop.yml
mode: monitor
allow: [country:IT]
paths:
  - path: /admin
    allow: [list:ufficio]
```

Il nome del file è il sottodominio: `vhosts/shop.yml` protegge `shop.tuodominio.it`.
`mode: monitor` vuol dire «osserva e basta».

**Secondo passo: dai la cartella al server.** Con Docker Compose:

```yaml
# docker-compose.yml
services:
  bore-server:
    environment:
      - BORE_FIREWALL_DIR=/firewall
      - BORE_FIREWALL_LOG=/firewall-log
    volumes:
      - ./firewall:/firewall:ro
      - ./firewall-log:/firewall-log
```

```bash
mkdir -p firewall-log && sudo chown 1000:1000 firewall-log   # il container è l'utente 1000
docker compose up -d
```

Con il binario le opzioni sono due, e i dati sui paesi si scaricano una volta (l'immagine
Docker li ha già dentro):

```bash
sudo mkdir -p /var/log/bore-firewall
sudo bore firewall update /etc/bore/firewall
bore server ... --firewall-dir /etc/bore/firewall --firewall-log /var/log/bore-firewall
```

**Terzo passo: guarda che cosa succederebbe.** Nella dashboard c'è la sezione
**Firewall**: la scheda *Events* mostra chi sarebbe stato fermato e perché. Puoi anche
chiederlo per un indirizzo qualunque, senza aspettare che arrivi:

```console
$ bore firewall check --vhost shop --path /admin --ip 203.0.113.10
203.0.113.10 (IT) to vhost shop for GET /admin: allowed
  file: vhosts/shop.yml
$ bore firewall check --vhost shop --path /admin --ip 203.0.113.99
203.0.113.99 (IT) to vhost shop for GET /admin: allowed, but only because of `mode: monitor`
  rule: /admin not in allow
  file: vhosts/shop.yml
$ bore firewall check --vhost shop --ip 198.51.100.7
198.51.100.7 (US) to vhost shop for GET /: allowed, but only because of `mode: monitor`
  rule: not in allow
  file: vhosts/shop.yml
```

(Dentro Docker: `docker exec bore-server ./bore firewall check ...`.)

**Quarto passo: accendi il blocco.** Quando ciò che vedi è ciò che vuoi, cancella la riga
`mode: monitor`. Dopo due secondi chi non è ammesso riceve `403`.

> Un errore in questi file non ti chiude fuori dal server: il firewall riguarda bore, non
> l'SSH della macchina. Fai attenzione solo se alla macchina ci arrivi **attraverso** bore.

---

## 2. La cartella

### 2.1 Un file per ogni cosa da proteggere

| File | Che cosa protegge | Chi viene controllato |
|---|---|---|
| `control.yml` | l'uso del server | i client bore e SSH |
| `admin.yml` | la dashboard e la sua API | chi apre `/admin/...` |
| `vhosts/<nome>.yml` | un sito: `bore vhost`, o `ssh -R` con un nome | i visitatori |
| `ports/<porta>.yml` | una porta pubblica: `bore local`, `ssh -R 3500:...` | chi si collega alla porta |
| `secret/<id>.yml` | un tunnel segreto | chi lo usa: `bore proxy`, `ssh -L` |
| `vpn/<id>.yml` | una VPN | chi si collega: `bore vpn connect` |
| `jump/<alias>.yml` | un jump host SSH | chi ci passa: `ssh -J` |
| `fastlink.yml` | i fast link (`curl -T`) | chi carica e chi scarica |
| `webtransfer.yml` | il web transfer | chi apre la pagina o la stanza |

Tutti sono facoltativi. Accanto a questi possono esserci:

| File | A che serve |
|---|---|
| `lists.yml` | dà un nome a gruppi di indirizzi, da usare negli altri file |
| `vhosts/_default.yml`, `ports/_default.yml`, ... | vale per tutti quelli che non hanno un file loro |
| `country.mmdb` | il database dei paesi, se non vuoi quello incluso |
| `reputation/attackers.txt`, `scanners.txt`, `ddos.txt` | gli indirizzi malevoli per il WAF, come sopra |

### 2.2 I nomi dei file

- L'estensione è `.yml` o `.yaml`.
- Per un vhost il nome è il **sottodominio**, non il dominio intero: `shop.yml`, non
  `shop.tuodominio.it.yml`. Maiuscole e minuscole non contano. Lo stesso per i jump host.
- Per tunnel segreti e VPN il nome è l'**id esatto**, maiuscole comprese. I caratteri che
  un file non può avere si scrivono in forma percentuale: l'id `casa/nas` è il file
  `casa%2Fnas.yml`.
- Due file sulla stessa cosa (`shop.yml` e `Shop.yaml`) sono un errore, e viene segnalato.
- I file da cui non arriva nessuna regola (un nome sbagliato, una cartella che non esiste)
  sono segnalati nel log, nella dashboard e da `bore firewall check`. I file nascosti,
  quelli che finiscono con `~` e i `.md` della cartella principale sono ignorati.

### 2.3 `_default.yml`: tutti gli altri

Un file `_default.yml` vale per i vhost (o le porte, i tunnel, ...) che non ne hanno uno
proprio. **Il file specifico lo sostituisce, non si somma**: ciò che non scrivi nel file
specifico non viene preso da quello predefinito.

```yaml
# vhosts/_default.yml
allow: [country:IT]
```

```yaml
# vhosts/blog.yml
allow: [any]
```

```console
$ bore firewall check --vhost blog --ip 198.51.100.7
198.51.100.7 (US) to vhost blog for GET /: allowed
  file: vhosts/blog.yml
$ bore firewall check --vhost shop --ip 198.51.100.7
198.51.100.7 (US) to vhost shop for GET /: REFUSED with 403
  rule: not in allow
  file: vhosts/_default.yml
```

`bore transfer link` pubblica un vhost dal nome casuale: per lui vale
`vhosts/_default.yml`.

### 2.4 `lists.yml`: i gruppi

```yaml
# lists.yml
ufficio: [203.0.113.10, 203.0.113.11]
casa: 203.0.113.99
fidati: [list:ufficio, list:casa, 10.0.0.0/8]
```

```yaml
# admin.yml
allow: [list:fidati]
```

Una lista può contenere tutto ciò che va in un `allow` (indirizzi, paesi, altre liste). I
nomi hanno lettere, cifre, `-` e `_`. Quando `lists.yml` cambia, cambiano insieme tutti i
file che lo usano.

### 2.5 Che cosa succede quando un file cambia

Il server guarda la cartella ogni secondo e applica un file quando è rimasto uguale per
due letture: un salvataggio a metà non viene mai applicato.

| Succede che... | Allora |
|---|---|
| un file cambia ed è giusto | vale entro circa due secondi; **le connessioni aperte non più ammesse vengono chiuse** |
| un file cambia e ha un errore | restano in vigore le regole di prima, e l'errore è segnalato |
| un file nuovo ha un errore | **quel** servizio è chiuso a tutti finché non lo correggi (gli altri no). Se il file dice `mode: monitor`, resta aperto |
| un file viene cancellato | le sue restrizioni finiscono |
| la cartella sparisce o diventa vuota di colpo | restano le ultime regole: di solito è un disco non montato |
| la cartella non c'è all'avvio | il server non parte |

La ragione è sempre la stessa: un errore non deve né aprire una porta che era chiusa, né
farti credere protetto quando non lo sei.

### 2.6 Gli errori

Un file è letto alla lettera. Una chiave sconosciuta, ripetuta, vuota o fuori posto è un
errore con il numero di riga, mai qualcosa che viene ignorato.

```yaml
# vhosts/shop.yml
allow: [country:IT]
paths:
  - path: /admin
    alow: [203.0.113.10]
```

```yaml
# ports/3500.yml
allow: [IT]
```

```console
$ bore firewall check
vhosts/shop.yml: NOT VALID: line 4: unknown field `alow`, expected one of `path`, `status`, `allow`, `deny`, `waf`, `rate-limit`
ports/3500.yml: NOT VALID: line 1: 'IT' alone means nothing: for the country write country:IT
...
```

`bore firewall check` controlla tutta la cartella senza toccare il server: usalo prima di
copiare i file in produzione. Se qualcosa non va esce con codice 1.

---

## 3. Come si decide

Per ogni visitatore, nell'ordine:

1. È **bannato**? Rifiutato.
2. È in un `deny`? Rifiutato.
3. C'è un `allow` e non è nell'elenco? Rifiutato.
4. Ha superato un `rate-limit`? Rifiutato, per ora.
5. Solo sui vhost: la richiesta incontra una regola del WAF in `block`? Rifiutata.

Altrimenti passa. Se nessun file riguarda ciò che chiede, passa sempre.

### 3.1 `allow` e `deny`

- Con il solo `deny` entrano tutti, tranne chi è nell'elenco.
- Con `allow` entra **solo** chi è nell'elenco.
- **`deny` vince sempre** su `allow`.

```yaml
# vhosts/shop.yml
allow: [country:IT, 198.51.100.7]
deny: [203.0.113.66]
```

```console
$ bore firewall check --vhost shop --ip 203.0.113.10
203.0.113.10 (IT) to vhost shop for GET /: allowed
  file: vhosts/shop.yml
$ bore firewall check --vhost shop --ip 203.0.113.66
203.0.113.66 (IT) to vhost shop for GET /: REFUSED with 403
  rule: deny 203.0.113.66
  file: vhosts/shop.yml
$ bore firewall check --vhost shop --ip 198.51.100.7
198.51.100.7 (US) to vhost shop for GET /: allowed
  file: vhosts/shop.yml
$ bore firewall check --vhost shop --ip 192.0.2.1
192.0.2.1 (FR) to vhost shop for GET /: REFUSED with 403
  rule: not in allow
  file: vhosts/shop.yml
```

### 3.2 I path

`paths` cambia le regole per una parte del sito. Funziona sui vhost e sulle porte.

- Un path vale per sé e per tutto ciò che c'è sotto: `/admin` copre `/admin/utenti`, non
  `/administrator`. Non ci sono asterischi.
- Se più path vanno bene, conta **il più lungo**.
- L'`allow` di un path **sostituisce** quello generale. Un path senza `allow` prende
  quello del path più vicino che lo contiene, o quello generale. Lo stesso per `status`.
- Il `deny` generale vale **anche** nei path, e si somma al loro.
- Maiuscole, minuscole e la barra finale non contano. Il `?` e ciò che segue neppure.

```yaml
# vhosts/shop.yml
allow: [country:IT]
deny: [203.0.113.66]
paths:
  - path: /admin
    allow: [203.0.113.10]
    status: 404
  - path: /admin/stato
    allow: [any]
  - path: /webhook
    allow: [198.51.100.0/24]
```

| Chi | Chiede | Risposta | Perché |
|---|---|---|---|
| `203.0.113.99` | `/` | passa | è in Italia |
| `203.0.113.99` | `/admin/utenti` | 404 | `/admin` ha un `allow` suo |
| `203.0.113.10` | `/ADMIN/` | passa | è in quell'`allow` |
| `198.51.100.7` | `/admin/stato` | passa | il path più lungo dice `any` |
| `198.51.100.7` | `/webhook/ordini` | passa | è nella rete ammessa lì |
| `203.0.113.99` | `/webhook` | 403 | l'`allow` del path sostituisce quello generale |
| `203.0.113.66` | `/admin/stato` | 404 | il `deny` generale vale dappertutto; lo `status` è quello di `/admin` |
| `203.0.113.99` | `/administrator` | passa | non è sotto `/admin` |

**Le scritture strane non aggirano le regole.** `/%61dmin`, `/x/../admin`, `//admin`,
`/admin;x=1`, `/admin%2Futenti` e simili possono essere letti da un'applicazione come
`/admin`. bore prova tutte le letture possibili, e la richiesta passa solo se passa in
**tutte**.

| Chi | Chiede | Risposta | Perché |
|---|---|---|---|
| `203.0.113.99` | `/%61dmin` | 404 | si legge `/admin` |
| `203.0.113.99` | `/x/%2e%2e/admin` | 404 | si legge `/admin` |
| `203.0.113.99` | `//admin;a=1/utenti` | 404 | si legge `/admin/utenti` |
| `203.0.113.99` | `/%00` | 400 | nessuno può dire come sarà letto |

**Un'eccezione: le lettere accentate.** Una `à` si può scrivere in due modi che a schermo
sono identici. Per quasi tutti i server sono due nomi diversi, per macOS e per alcuni NAS lo
stesso. Se la cartella da proteggere ha un accento e sta su uno di questi, metti la regola
sulla cartella che la contiene.

### 3.3 `mode: monitor`

Con `mode: monitor` un file **non rifiuta nessuno**, qualunque cosa dica: né gli
indirizzi, né i path, né i limiti, né il WAF. Tutto ciò che avrebbe rifiutato finisce
negli eventi come *would be blocked*. È il modo giusto di cominciare con un servizio in uso.

Prima di togliere `mode: monitor` da un sito, apri *Firewall → Vhosts* e cliccalo: dice quante
richieste sarebbero state rifiutate e quali indirizzi guardare, perché possono essere visitatori
onesti ([10.1](#101-la-dashboard)).

---

## 4. Le chiavi di un file

| Chiave | Che cosa dice | Dove |
|---|---|---|
| `mode` | `enforce` (predefinito) rifiuta, `monitor` osserva | ovunque |
| `allow` | chi può entrare; se manca, tutti | ovunque, e nei path |
| `deny` | chi non può | ovunque, e nei path |
| `status` | la risposta a chi è rifiutato: `403` (predefinito) o `404` | dove si parla HTTP, e nei path |
| `paths` | regole per una parte del sito | `vhosts/`, `ports/` |
| `waf` | gli attacchi da riconoscere ([sezione 7](#7-il-waf)) | `vhosts/`, e nei path |
| `rate-limit` | quante richieste può fare ognuno ([sezione 8](#8-limiti-e-ban)) | ovunque, e nei path |
| `ban` | chi insiste resta fuori per un po' ([sezione 8](#8-limiti-e-ban)) | ovunque, non nei path |

Un file deve limitare qualcosa: uno vuoto, o che non restringe niente, è un errore. Per
dire «qui non ci sono limiti» scrivi `allow: [any]`.

### 4.1 Che cosa può stare in `allow`, `deny` ed `except`

| Voce | Esempio | Chi è |
|---|---|---|
| indirizzo | `203.0.113.10`, `2001:db8::1` | quello e basta |
| rete | `203.0.113.0/24`, `2001:db8::/32` | tutti i suoi indirizzi |
| paese | `country:IT` | chi si collega da lì (due lettere, [ISO 3166](https://it.wikipedia.org/wiki/ISO_3166-1_alpha-2)) |
| continente | `continent:EU` | `AF AN AS EU NA OC SA` |
| lista | `list:ufficio` | chi è in quel gruppo di `lists.yml` |
| `private` | | gli indirizzi delle reti interne: `10.x`, `172.16-31.x`, `192.168.x`, `127.x`, `169.254.x`, `100.64-127.x` (Tailscale, NAT degli operatori), `::1`, `fc00::/7`, `fe80::/10` |
| `any` | | chiunque |

Una sola voce si può scrivere senza parentesi: `allow: country:IT`. I nomi di dominio non
sono ammessi: servono indirizzi.

IPv4 e IPv6 sono separati: `0.0.0.0/0` non comprende chi arriva in IPv6. Per tutti e due
c'è `any`.

### 4.2 Che cosa vede chi è rifiutato

| Dove | Che cosa riceve |
|---|---|
| vhost, dashboard, fast link, web transfer, porte con `paths` | `403` o `404`, senza testo; `429` se ha superato un limite |
| porte senza `paths` | la connessione si chiude |
| `control.yml` | la connessione si chiude prima di dire qualsiasi cosa: non si scopre nemmeno che c'è un server SSH |
| tunnel segreti, VPN | un messaggio: `the firewall of this server does not let you reach 'id'` |
| jump host | la stessa risposta di un alias che non esiste |

`status: 404` serve a non far capire che c'è qualcosa.

---

## 5. Che cosa si può proteggere

### 5.1 `control.yml`: chi può usare il server

Controlla chi apre tunnel e chi li usa: i client `bore` e i client SSH del gateway. **Non**
riguarda i visitatori dei siti, nemmeno quando siti e client passano dalla stessa porta
443.

```yaml
# control.yml
mode: monitor
allow: [country:IT, private]
ban: { after: 5, within: 10m, for: 1h }
```

- Comincia **sempre** in `monitor`, per almeno un giorno. Un tunnel che parte da un server
  in un altro paese (un VPS, un cloud) sarebbe tagliato fuori: in `monitor` lo vedi negli
  eventi, con il nome del tunnel che apre.
- Quando blocca, chi è rifiutato non arriva a dire che tunnel voleva: l'evento ha solo
  l'indirizzo e il tipo di client (`bore client` o `ssh`).
- Chi usa un tunnel segreto, una VPN o un jump host è un client: deve passare da
  `control.yml` **e** dal file di quel tunnel.
- Una modifica che esclude un client già collegato lo scollega, e i suoi tunnel cadono.

### 5.2 `admin.yml`: la dashboard

```yaml
# admin.yml
allow: [203.0.113.10, 10.0.0.0/8]
status: 404
ban: { after: 5, within: 10m, for: 1d }
```

Vale per la pagina e per l'API (`/admin/...`). Il token serve comunque. Con `ban`, ogni
token sbagliato conta.

### 5.3 `vhosts/`: i siti

È il caso con più possibilità: `paths`, `waf`, limiti per richiesta. Ogni richiesta è
giudicata, non solo la prima di una connessione. Un WebSocket è giudicato quando si apre:
ciò che ci passa dentro non è guardato.

Vale per tutti i modi di pubblicare un sito: `bore vhost`, con o senza `--udp`, e `ssh -R`.
Chi arriva in `http://` e viene rimandato a `https://` è giudicato lì.

### 5.4 `ports/`: le porte pubbliche

Senza `paths` la porta porta qualsiasi cosa (SSH, database, giochi), e si giudica ogni
**connessione**:

```yaml
# ports/2222.yml
allow: [203.0.113.0/24, country:SM]
```

Con `paths` si giudica ogni **richiesta**, come su un vhost, e la porta accetta **solo
HTTP**: tutto il resto viene chiuso.

```yaml
# ports/3500.yml
allow: [country:IT]
paths:
  - { path: /admin, allow: [203.0.113.10] }
```

- Se il servizio dietro la porta parla HTTPS da sé, bore non può leggere i path. Togli
  `paths`, oppure fai fare l'HTTPS a bore (`bore local --https`).
- Con `paths` attivi, chi si collega e non dice niente per 3 secondi viene chiuso.
- Una porta con un file suo **non viene mai assegnata a caso** a un altro tunnel: la ottiene
  solo chi la chiede per numero.
- Il WAF non è disponibile sulle porte: per averlo, pubblica il servizio con `bore vhost`.

### 5.5 `secret/`, `vpn/`, `jump/`: i tunnel privati

Controllano chi **entra**, non chi offre il servizio.

```yaml
# secret/nas.yml
allow: [country:IT]
```

```yaml
# vpn/ufficio.yml
allow: [203.0.113.0/24]
```

```yaml
# jump/lab.yml
allow: [203.0.113.10]
```

```console
$ bore firewall check --secret nas --ip 198.51.100.7
198.51.100.7 (US) to secret nas: REFUSED
  rule: not in allow
  file: secret/nas.yml
$ bore firewall check --jump lab --ip 203.0.113.10
203.0.113.10 (IT) to jump lab: allowed
  file: jump/lab.yml
```

Un tunnel segreto o una VPN che stanno già parlando **direttamente** in UDP non passano dal
server: se una modifica li esclude, il server chiude la sua parte, ma il tratto diretto
può durare finché uno dei due non si ferma.

### 5.6 `fastlink.yml` e `webtransfer.yml`

```yaml
# fastlink.yml
allow: [country:IT]
```

```yaml
# webtransfer.yml
allow: [203.0.113.0/24]
```

Se una modifica esclude chi sta scaricando un fast link, la connessione si chiude al
primo byte successivo.

---

## 6. I paesi

`country:XX` e `continent:XX` usano un database che dice a chi è assegnato ogni indirizzo.
L'immagine Docker lo ha dentro, quello del giorno in cui è stata costruita. Con il binario
lo scarica `bore firewall update` ([sezione 12](#12-paesi-e-liste-sempre-aggiornati)).

- Un indirizzo **di cui non si conosce il paese** non corrisponde a nessun `country:`. Con
  `allow: [country:IT]` resta fuori. È il caso di tutti gli indirizzi privati: se ti
  servono, aggiungi `private`.
- Il paese è quello di chi gestisce la rete, giusto quasi sempre ma non sempre. Se un
  cliente risulta all'estero, aggiungi il suo indirizzo all'`allow`.
- Con una VPN chiunque può apparire da un altro paese. Chiudere ai paesi toglie il grosso
  del rumore, non sostituisce una password.
- Se un file usa un paese e il database non c'è, il file non è valido, e lo dice.

**Prima di aprire un sito a un paese solo, pensa a chi non è una persona:**

| Chi | Perché arriva dall'estero | Che cosa fare |
|---|---|---|
| Let's Encrypt | controlla `/.well-known/acme-challenge/` da più paesi, se il certificato lo fa la tua applicazione | un path con `allow: [any]` |
| pagamenti, GitHub, notifiche (webhook) | chiamano dai loro data center | un path con le loro reti |
| Google e gli altri motori di ricerca | visitano da reti americane | aprire, se il sito deve trovarsi |
| anteprime dei link (WhatsApp, Telegram, Slack) | idem | aprire, se servono |
| il tuo servizio di monitoraggio | dipende | il suo indirizzo in `allow` |

```yaml
# vhosts/shop.yml
allow: [country:IT]
paths:
  - { path: /.well-known/acme-challenge, allow: [any] }
  - { path: /webhook/pagamenti, allow: [198.51.100.0/24] }
```

---

## 7. Il WAF

Il WAF riconosce una richiesta fatta per attaccare: uno script infilato in un campo, un
percorso che cerca `/etc/passwd`, un programma che scandaglia il sito. Funziona **solo sui
vhost**.

Le regole sono quelle che AWS attiva di base nel suo WAF, con gli stessi nomi e le stesse
azioni, divise in tre gruppi:

| Gruppo | Regole | Nome in AWS | Che cosa ferma |
|---|---|---|---|
| `ip-reputation` | 3 | Amazon IP reputation list | indirizzi noti per attacchi e scansioni |
| `core` | 23 | Core rule set | gli attacchi comuni a ogni sito |
| `known-bad-inputs` | 20 | Known bad inputs | falle famose: Log4j, Spring, React, ... |

### 7.1 Accenderlo senza danni

**Prima si conta, poi si blocca.** Qualunque WAF, anche quello di AWS, può scambiare una
richiesta onesta per un attacco: dipende da che cosa fa la tua applicazione.

*Primo passo*, contare:

```yaml
# vhosts/shop.yml
waf: count
```

*Secondo passo*: usa il sito come sempre per qualche giorno, poi guarda la dashboard
(*Firewall → Vhosts*, il tuo sito, pagina *WAF*). Per ogni regola scattata chiediti: era un attacco?
Per farti un'idea subito, la [tabella 7.5](#75-regole-che-danno-fastidio-alle-applicazioni)
dice quali regole toccano quali applicazioni.

*Terzo passo*, bloccare, lasciando fuori ciò che serve alla tua applicazione:

```yaml
# vhosts/shop.yml
waf:
  ip-reputation: block
  known-bad-inputs: block
  core:
    action: block
    rules:
      SizeRestrictions_BODY: count
```

`SizeRestrictions_BODY` rifiuta ogni richiesta più grande di 8 KB: quasi tutti i siti che
ricevono file, foto o moduli lunghi devono lasciarla in `count`.

### 7.2 Le azioni

| Azione | Effetto |
|---|---|
| `block` | la richiesta è rifiutata e non arriva mai all'applicazione |
| `count` | passa, e viene contata negli eventi |
| `disabled` | la regola non viene nemmeno provata |

Si può dare un'azione a tutto (`waf: count`), a un gruppo (`core: block`), o a un gruppo
con delle eccezioni (`action` più `rules`). Un gruppo che non nomini è spento.

**Come in AWS, `block` su un gruppo non blocca proprio tutto.** Nove regole restano in
`count` finché non le nomini una per una (nelle tabelle qui sotto hanno `count` nella
seconda colonna):

```yaml
# vhosts/shop.yml
waf:
  known-bad-inputs:
    action: block
    rules:
      Java4Shell_BODY: block
      Java4Shell_QUERYARGUMENTS: block
```

### 7.3 Tutte le regole

La seconda colonna è ciò che fa la regola quando il suo gruppo è in `block`.
`bore firewall rules` stampa lo stesso elenco.

**`ip-reputation`** — chi è il visitatore

| Regola | Azione | Che cosa cerca |
|---|---|---|
| `AWSManagedIPReputationList` | block | indirizzi in `reputation/attackers.txt`: segnalati da più liste pubbliche per attacchi |
| `AWSManagedReconnaissanceList` | block | indirizzi in `reputation/scanners.txt`: chi scandaglia tutta Internet (Censys, Shodan, ...) |
| `AWSManagedIPDDoSList` | count | indirizzi in `reputation/ddos.txt`. Non esiste una lista pubblica affidabile: la regola funziona solo se il file lo metti tu |

**`core`** — gli attacchi comuni

| Regola | Azione | Che cosa cerca | Esempio |
|---|---|---|---|
| `NoUserAgent_HEADER` | block | richieste senza `User-Agent`: di solito script | `User-Agent:` |
| `UserAgent_BadBots_HEADER` | block | lo `User-Agent` dei programmi che cercano falle | `User-Agent: Nmap Scripting Engine` |
| `SizeRestrictions_QUERYSTRING` | block | più di 2.048 byte dopo il `?` | |
| `SizeRestrictions_Cookie_HEADER` | block | più di 10.240 byte di cookie | |
| `SizeRestrictions_BODY` | block | più di 8.192 byte di contenuto | |
| `SizeRestrictions_URIPATH` | block | più di 1.024 byte di path | |
| `EC2MetaDataSSRF_BODY` | block | l'indirizzo da cui un server in cloud prende le sue credenziali, in qualunque forma | `body: url=http://169.254.169.254/latest/` |
| `EC2MetaDataSSRF_COOKIE` | block | idem, nei cookie | `Cookie: next=http://169.254.169.254/` |
| `EC2MetaDataSSRF_URIPATH` | block | idem, nel path | `/proxy/http://169.254.169.254/` |
| `EC2MetaDataSSRF_QUERYARGUMENTS` | block | idem, dopo il `?` | `/leggi?url=http://2852039166/` |
| `GenericLFI_QUERYARGUMENTS` | block | percorsi che escono dal sito, o file del sistema | `/?pagina=../../etc/passwd` |
| `GenericLFI_URIPATH` | block | idem, nel path | `/static/..%2f..%2fapp` |
| `GenericLFI_BODY` | block | idem, nel contenuto | `body: file=../../etc/shadow` |
| `RestrictedExtensions_URIPATH` | block | file che non sono per i visitatori: `.log`, `.ini`, `.conf`, `.sql`, `.bak`, `.key`, `.db`, ... | `/logs/server.log` |
| `RestrictedExtensions_QUERYARGUMENTS` | block | idem, dopo il `?` | `/scarica?file=app.ini` |
| `GenericRFI_QUERYARGUMENTS` | block | un URL che ha un indirizzo IP al posto del nome: di solito il server di chi attacca | `/?pagina=http://198.51.100.9/x.txt` |
| `GenericRFI_BODY` | block | idem, nel contenuto | `body: pagina=ftp://198.51.100.9/x` |
| `GenericRFI_URIPATH` | block | idem, nel path | `/apri/http://198.51.100.9/x` |
| `CrossSiteScripting_COOKIE` | block | codice da far eseguire al browser di un altro | `Cookie: tema=<script>alert(1)</script>` |
| `CrossSiteScripting_HEADER` | block | idem, negli altri header | `Referer: https://a.it/?<img src=x onerror=alert(1)>` |
| `CrossSiteScripting_QUERYARGUMENTS` | block | idem, dopo il `?` | `/?q=<script>alert(1)</script>` |
| `CrossSiteScripting_BODY` | block | idem, nel contenuto | `body: testo=<svg onload=alert(1)>` |
| `CrossSiteScripting_URIPATH` | block | idem, nel path | `/%3Cscript%3Ealert(1)%3C/script%3E` |

**`known-bad-inputs`** — le falle famose

| Regola | Azione | Che cosa cerca | Esempio |
|---|---|---|---|
| `JavaDeserializationRCE_HEADER` | block | oggetti Java che eseguono comandi (Spring4Shell e simili) | `X-Run: (java.lang.Runtime).getRuntime().exec("id")` |
| `JavaDeserializationRCE_BODY` | block | idem, nel contenuto | `body: class.module.classLoader.resources=x` |
| `JavaDeserializationRCE_URIPATH` | block | idem, nel path | `/%24%7B%40java.lang.Runtime%40getRuntime()%7D/` |
| `JavaDeserializationRCE_QUERYSTRING` | block | idem, dopo il `?` | `/?x=T(java.lang.Runtime).getRuntime()` |
| `Host_localhost_HEADER` | block | `Host: localhost`. Con bore non può accadere: un nome che non è un vhost riceve già `421` | |
| `PROPFIND_METHOD` | block | il metodo `PROPFIND`, che un sito normale non usa (ma WebDAV sì) | `PROPFIND /` |
| `ExploitablePaths_URIPATH` | block | file e cartelle che solo un attaccante chiede: `/.env`, `/.git/`, `/WEB-INF/`, `/wp-config.php~`, ... | `/.env` |
| `Log4JRCE_HEADER` | block | Log4Shell (CVE-2021-44228) | `User-Agent: ${jndi:ldap://example.com/a}` |
| `Log4JRCE_QUERYSTRING` | block | idem, dopo il `?` | `/?x=${jndi:ldap://example.com/a}` |
| `Log4JRCE_BODY` | block | idem, nel contenuto | `body: nome=${jndi:ldap://example.com/a}` |
| `Log4JRCE_URIPATH` | block | idem, nel path | `/$%7Bjndi:ldap://example.com/a%7D` |
| `ReactJSRCE_BODY` | block | comandi per un server React (CVE-2025-55182) | |
| `ApacheMod_HTTP2` | count | una falla dell'HTTP/2 di Apache (CVE-2026-119618). Con bore non può accadere: i vhost parlano HTTP/1.1 | |
| `Java4Shell_BODY` | count | un Base64 fatto per rompere il lettore di Java (CVE-2026-114938) | |
| `Java4Shell_QUERYARGUMENTS` | count | idem, dopo il `?` | |
| `Java4Shell_HEADER` | count | idem, negli header e nei cookie | |
| `Java4Shell_AUTHORIZATION_HEADER` | count | idem, in `Authorization` | |
| `Ruby2Shell_METHODOVERRIDE_HEADER` | count | un metodo fatto per rompere Ruby (CVE-2026-132825) | |
| `Ruby2Shell_MethodOverride_BODY` | count | idem, in un modulo | |
| `Ruby2Shell_MULTIPARTMETHOD` | count | idem, in un modulo con allegati | |

I testi vengono letti come li leggerebbe l'applicazione: decodificati (anche tre volte),
dentro JSON, XML, moduli e allegati, con le entità HTML e gli `\u003c` di JavaScript.

### 7.4 Le eccezioni

**Una regola** che non va bene per la tua applicazione:

```yaml
# vhosts/desk.yml
waf:
  core: { action: block, rules: { NoUserAgent_HEADER: disabled } }
```

**Un path** in cui le regole devono essere diverse. Ciò che non nomini resta come nel resto
del sito:

```yaml
# vhosts/blog.yml
waf: { core: block, known-bad-inputs: block }
paths:
  - path: /wp-admin
    waf:
      core:
        rules: { CrossSiteScripting_BODY: count, SizeRestrictions_BODY: count }
  - path: /dav
    waf: disabled
```

```console
$ bore firewall check --vhost blog --ip 203.0.113.9 -X POST --path /commenti --body 'testo=<iframe src=//a.it>'
203.0.113.9 (IT) to vhost blog for POST /commenti: REFUSED with 403
  rule: CrossSiteScripting_BODY
  file: vhosts/blog.yml
  waf: CrossSiteScripting_BODY (block, CRS 941160): <iframe
$ bore firewall check --vhost blog --ip 203.0.113.9 -X POST --path /wp-admin/post.php --body 'testo=<iframe src=//a.it>'
203.0.113.9 (IT) to vhost blog for POST /wp-admin/post.php: allowed
  file: vhosts/blog.yml
  waf: CrossSiteScripting_BODY (count, CRS 941160): <iframe
```

**Chi** il WAF non deve guardare: il tuo scanner, l'ufficio, un'altra tua macchina.

```yaml
# vhosts/shop.yml
waf:
  core: block
  except: [203.0.113.10, private]
```

Queste sorgenti saltano il WAF, non il resto: `deny`, `allow` e limiti valgono anche per
loro. In un path, `except` sostituisce quello generale.

### 7.5 Regole che danno fastidio alle applicazioni

| Se l'applicazione... | scatta | e puoi scrivere |
|---|---|---|
| riceve file, foto o moduli lunghi (quasi tutte) | `SizeRestrictions_BODY` | `count` |
| è usata da dispositivi, app o script senza `User-Agent` (RustDesk, sensori, automazioni) | `NoUserAgent_HEADER` | `disabled` |
| è una cartella di rete WebDAV (Nextcloud, dufs, ownCloud) | `PROPFIND_METHOD` | `disabled` |
| mostra file, sorgenti o log (Gitea, GitLab, file manager) | `RestrictedExtensions_URIPATH`, `ExploitablePaths_URIPATH`, `GenericLFI_BODY` | `count`, o `waf: count` sul path dei file |
| fa scrivere HTML o codice (WordPress, forum, ticket, wiki) | `CrossSiteScripting_BODY` | `count` sul path dell'editor |
| riceve indirizzi come `http://192.168.1.5/` (Home Assistant, Uptime Kuma, Grafana, Portainer) | `GenericRFI_BODY`, `GenericRFI_QUERYARGUMENTS` | `count` |
| ha accessi con SAML o URL lunghissimi | `SizeRestrictions_QUERYSTRING` | `count` |
| condivide il dominio con molti altri siti, e quindi i cookie | `SizeRestrictions_Cookie_HEADER` | `count` |

Le prime tre righe vengono da siti veri: con `NoUserAgent_HEADER` in `block`, RustDesk
smetterebbe di funzionare del tutto.

### 7.6 Il contenuto delle richieste

- Si guardano i **primi 8 KB** del contenuto (come AWS): ciò che viene dopo passa senza
  controllo. `SizeRestrictions_BODY` in `block` chiude questa strada, dove si può.
- Se una regola in `block` può rifiutare il contenuto, l'applicazione non riceve niente
  finché quegli 8 KB non sono stati guardati. Un invio lento non resta fermo: dopo mezzo
  secondo di silenzio ciò che è arrivato passa, tranne l'ultimo pezzo, che aspetta il
  giudizio. Quindi l'applicazione **non ha mai una richiesta intera che il WAF rifiuta**.
- In `count` niente è trattenuto.
- Un contenuto **compresso dal client** (`Content-Encoding: gzip`) non viene aperto. I
  browser non lo fanno mai; alcune applicazioni, come quelle in Express, lo accettano.
- Dentro un WebSocket, e in ciò che il sito **risponde**, il WAF non guarda.

### 7.7 Differenze da AWS

- AWS non pubblica i suoi modelli. Quelli di bore vengono dall'
  [OWASP Core Rule Set](https://coreruleset.org), il più usato al mondo, con le firme
  pubbliche delle falle recenti: le richieste fermate sono quasi le stesse, non identiche.
  Dove il CRS dà troppi falsi allarmi è stato reso più preciso.
- Le liste di indirizzi sono pubbliche ([sezione 12](#12-paesi-e-liste-sempre-aggiornati)),
  non quelle di Amazon.
- `EC2MetaDataSSRF` riconosce anche gli altri cloud, non solo Amazon.
- Non ci sono regole contro la **SQL injection**: in AWS sono un gruppo a parte, che non è
  tra questi tre.

---

## 8. Limiti e ban

### 8.1 `rate-limit`: quante richieste può fare ognuno

```yaml
# vhosts/shop.yml
rate-limit: { requests: 300, per: 1m, except: [private] }
paths:
  - path: /login
    rate-limit: { requests: 10, per: 1m }
```

- Il limite è **per sorgente**: un indirizzo IPv4, o una rete `/64` in IPv6 (chi ha l'IPv6
  ha quasi sempre una `/64` intera).
- Si possono fare subito tutte le richieste, poi tornano in modo uniforme: con 10 al minuto,
  una ogni 6 secondi.
- Chi supera il limite riceve `429` con `Retry-After`, che dice quanto aspettare. Le
  richieste rifiutate non consumano niente.
- Il limite di un path si **somma** a quello generale: una richiesta a `/login` conta in
  tutti e due.
- Sui vhost e sulle porte con `paths` si contano le **richieste**; altrove le
  **connessioni**. Un browser che apre una pagina ne fa facilmente 50 o 100: su un sito
  intero resta largo, e stringi solo dove serve, come `/login`.
- `per` va da `1s` a `1d`; `requests` arriva a 1.000.000.

Attenzione a chi condivide un indirizzo: un ufficio, un operatore mobile. Per loro il
limite è unico.

### 8.2 `ban`: chi insiste resta fuori

```yaml
# vhosts/shop.yml
allow: [country:IT]
waf: { core: { action: block, rules: { SizeRestrictions_BODY: count } } }
ban: { after: 10, within: 5m, for: 1h, except: [203.0.113.10] }
```

Chi viene rifiutato 10 volte in 5 minuti resta fuori un'ora, qualunque cosa chieda.

- Contano **tutti i rifiuti** di quel file: indirizzo, path, limiti, WAF in `block`. Non
  contano le regole WAF in `count`.
- Contano anche le **password sbagliate**: il segreto dei client bore e la password SSH
  (in `control.yml`), il token della dashboard (in `admin.yml`). Le chiavi SSH sconosciute
  no: un client onesto le offre tutte, una dopo l'altra.
- Il ban vale per quel file soltanto: chi è bannato da `shop` può ancora aprire `blog`.
- Chi è già collegato non viene staccato; la sua prossima richiesta, o connessione, è
  rifiutata.
- `within` arriva a `1d`, `for` a `30d`, `after` a 10.000.
- La dashboard mostra chi è bannato e per quanto. Per far rientrare qualcuno aggiungilo a
  `except` o modifica il file: **ogni modifica del file azzera limiti e ban**.
- Un riavvio del server azzera i limiti. I ban invece continuano, se c'è `--firewall-log` e il file
  è rimasto uguale (anche `lists.yml`).

In `mode: monitor` limiti e ban sono contati e mostrati, mai applicati.

---

## 9. Dietro un proxy o una CDN

Se davanti a bore c'è un altro proxy (Cloudflare, nginx, un bilanciatore), tutti i
visitatori arrivano con l'indirizzo **del proxy**. Il firewall deve sapere quali proxy
ascoltare. Si dice nel file di configurazione dei vhost, non in questa cartella:

```yaml
# config.yml
base_domain: tuodominio.it
trusted_proxies: [10.0.0.0/8]
```

- Se la connessione viene da uno di questi indirizzi, il visitatore è quello che il proxy
  scrive in `X-Forwarded-For`. Chiunque altro scriva quell'header non viene creduto.
- Con più proxy in fila si risale fino al primo che non è nell'elenco.
- Vale per vhost, dashboard, fast link, web transfer e porte con `paths`. Le porte senza
  `paths`, `control.yml` e i tunnel non hanno header da leggere: lì conta l'indirizzo della
  connessione.
- Senza `trusted_proxies`, dietro un proxy, `allow: [country:IT]` guarda il paese **del
  proxy**, e un ban colpisce tutti insieme.

**Docker può nascondere gli indirizzi.** Se nella dashboard i visitatori hanno indirizzi
come `172.17.0.1`, è Docker che li copre: succede soprattutto a chi arriva in IPv6 su una
rete Docker solo IPv4. In quel caso `private` in un `allow` farebbe entrare **chiunque**.
Usa `network_mode: host`, oppure attiva l'IPv6 sulla rete di Docker, e controlla gli eventi
prima di usare `private`.

---

## 10. Dashboard, eventi e log

### 10.1 La dashboard

La sezione **Firewall** ha cinque schede. È in sola lettura: le regole si cambiano solo nei
file.

- **Rules**: ogni file, che cosa protegge, in che stato è, che cosa ha fatto nelle ultime
  24 ore. Un `_default.yml` dice anche quali sono, adesso, i nomi senza un file loro (*every
  other vhost: blog, shop*). Un clic mostra le regole complete. Sotto: le liste, i dati e la
  loro età, i file che non servono a niente.
- **Vhosts**: una riga per ogni sito, e con un clic tutto ciò che c'è da sapere su di lui
  (vedi sotto).
- **Events**: chi, da dove, che cosa voleva, quale regola, quante volte, 40 righe per pagina.
  Si filtra per esito, componente e testo; il testo si può scrivere come lo si legge nella
  tabella o come è arrivato (`%2e%2e`).
- **Summary**: quanto è arrivato e che cosa hanno trovato le regole, ora per ora. Il grafico ha
  la legenda e i numeri: passa sopra una barra per leggerla, cliccala per vedere i suoi eventi.
  Poi gli indirizzi, i paesi e le regole più frequenti, che cosa cercavano, chi è bannato
  adesso. In fondo **Who gets in?** risponde come `bore firewall check`.
- **History**: gli ultimi 30 giorni, 3 o 12 mesi, di tutto o di un solo componente: quanti sono
  arrivati e quanti sono stati rifiutati, giorno per giorno e mese per mese, da quali paesi e per
  quali regole.

**Le richieste si leggono.** Chi attacca scrive in codice
(`/%2e%2e/%2e%2e/etc/passwd`): la dashboard mostra il testo vero (`/../../etc/passwd`) e, quando
lo riconosce, che cosa cercava (*files of the system*, *passwords and keys*, *WordPress*,
*routers and cameras*...). È solo un aiuto per chi legge, ricavato dal path: nessuna regola ne
tiene conto. Il dettaglio di un evento ha anche la richiesta come è arrivata.

**Un sito, in profondità.** In *Vhosts*, un clic su un sito apre:

| Pagina | Che cosa dice |
|---|---|
| *Overview* | in poche frasi, che cosa conta: se è protetto e da quale file, e quante richieste sono state rifiutate o, in `monitor`, **lo sarebbero state con `mode: enforce`**. Poi i grafici, le regole trovate, che cosa cercavano |
| *Visitors* | ogni indirizzo: paese, richieste, quante rifiutate, se è nelle liste. **look at it** segna chi è stato fermato solo per qualche richiesta: può essere un visitatore onesto |
| *Events* | gli eventi di quel sito |
| *WAF* | tutte le regole, che cosa cercano, l'azione su quel sito e quante volte sono scattate; sotto, i path dove cambiano |
| *Rules* | che cosa vale path per path, con ciò che arriva da sopra; le liste usate; il file come è scritto, con la riga dell'errore se c'è |
| *History* | un anno di giorni di quel sito |
| *Site* | il client che lo serve, le intestazioni aggiunte, i limiti del server |
| *Try* | *Who gets in?* per quel sito |

Nelle altre sezioni uno scudo segna ciò che ha un file.

| Stato di un file | Vuol dire |
|---|---|
| *active* | in vigore |
| *monitor* | osserva e basta |
| *old rules* | l'ultima modifica ha un errore: valgono le regole di prima |
| *closed* | il file non è mai stato giusto: non entra nessuno |
| *not applied* | il file non è mai stato giusto, ma chiede solo di osservare: entrano tutti |

| Esito di un evento | Vuol dire |
|---|---|
| *blocked* | rifiutato |
| *would be blocked* | passato solo grazie a `mode: monitor` |
| *counted* | passato: la regola del WAF è in `count`, oppure era una password sbagliata |
| *closed* | era collegato, e una modifica lo ha escluso |

**Che cosa viene ricordato.**

| | Per quanto | Con gli indirizzi |
|---|---|---|
| Gli eventi: chi, che cosa voleva, quale regola | 7 giorni | sì |
| Chi arriva, ammesso o no: i numeri per ora e per paese, e gli ultimi 1.000 indirizzi di ogni componente che ha delle regole | 7 giorni | sì |
| I totali di ogni giorno, per componente, paese e regola | 1 anno | no |

Delle richieste ammesse non c'è un elenco, solo i numeri. Con `--firewall-log` tutto questo si
ritrova dopo un riavvio, insieme a chi è bannato; senza, sta in memoria e ricomincia da zero. La
dashboard dice da quando conta, e non mostra come zero ciò che non sa.

Una richiesta che trova due regole del WAF è **una** richiesta e **due** eventi: per questo i due
conti possono essere diversi. I periodi sono di ore intere; i giorni di *History* sono quelli UTC.

### 10.2 I file che restano

Con `--firewall-log DIR` (`BORE_FIREWALL_LOG`) il server scrive in quella cartella ciò che deve
sopravvivere a un riavvio:

| File | Che cosa contiene | Quando si scrive |
|---|---|---|
| `firewall.log` | gli eventi, uno per riga; al massimo 5 file da 20 MB | ogni 5 secondi |
| `traffic.json` | chi è arrivato negli ultimi 7 giorni e chi è bannato adesso | ogni minuto |
| `history.json` | i totali di ogni giorno, per un anno: pochi MB | a mezzanotte UTC |
| `last-day.json` | traffico e connessioni delle ultime 24 ore, per i grafici di Metrics: niente indirizzi | ogni minuto |

- Quando il server si ferma (`docker stop`, `systemctl stop`) scrive ciò che manca. Se invece cade
  la corrente si perde al massimo l'ultimo minuto.
- `traffic.json`, `history.json` e `last-day.json` sono solo per bore, e si possono cancellare a
  server fermo: i numeri ricominciano da zero e i ban finiscono. Se uno è rovinato il server parte
  lo stesso e lo dice nel log; i primi due li mette da parte come `.damaged`.
- `firewall.log` e `traffic.json` contengono gli **indirizzi IP dei visitatori**: tienine conto se
  copi o conservi quella cartella. In `history.json` e `last-day.json` non ce ne sono.

`firewall.log` si può leggere anche con altri programmi. Ogni riga è un oggetto JSON:

```json
{"time":"2026-12-30T10:15:30Z","ip":"198.51.100.7","country":"US","kind":"vhost","name":"shop","request":"GET /admin","rule":"/admin not in allow","outcome":"blocked","count":3}
```

`count` è quante volte è successo dall'ultima riga uguale. `outcome` è `blocked`,
`would-block`, `counted` o `closed`. Non ci sono mai la parte dopo il `?`, le password, i
cookie o il contenuto delle richieste.

```bash
# Gli indirizzi più bloccati
jq -r 'select(.outcome == "blocked") | "\(.count) \(.ip) \(.country // "-")"' firewall.log \
  | awk '{n[$2" "$3]+=$1} END {for (a in n) print n[a], a}' | sort -rn | head

# Che cosa bloccherebbe un file in monitor
jq -r 'select(.outcome == "would-block" and .name == "shop") | "\(.ip) \(.request) \(.rule)"' firewall.log
```

### 10.3 L'API

Le stesse cose, in JSON, con il token della dashboard:

```bash
API=https://bore.tuodominio.it/admin/api/v1/firewall
curl -H "Authorization: Bearer $TOKEN" "$API"                                    # regole e stato
curl -H "Authorization: Bearer $TOKEN" "$API/events?hours=24&outcome=blocked"    # eventi
curl -H "Authorization: Bearer $TOKEN" "$API/events?limit=40&offset=40"          # la seconda pagina
curl -H "Authorization: Bearer $TOKEN" "$API/summary?hours=24"                   # riepilogo e ban
curl -H "Authorization: Bearer $TOKEN" "$API/history?days=30"                    # giorno per giorno
curl -H "Authorization: Bearer $TOKEN" "$API/vhosts?hours=24"                    # i siti, uno per riga
curl -H "Authorization: Bearer $TOKEN" "$API/detail?kind=vhost&name=shop"        # tutto su un sito
curl -H "Authorization: Bearer $TOKEN" "$API/check?kind=vhost&name=shop&ip=203.0.113.9&path=/admin"
```

- `events` accetta `hours` (24 se manca, 168 al massimo) oppure `since` e `until` in secondi dal
  1970, `outcome`, `kind`, `name`, `text`, `limit` (500 al massimo) e `offset`. `found` è quante
  righe ci sono in tutto.
- `history` accetta `days` (30 se manca, 366 al massimo), `kind` e `name`.
- `detail` vale per ogni componente, non solo per i siti: `kind=port&name=2222`, `kind=admin`.

### 10.4 Conservare i dati, per affinare le regole

bore ricorda gli eventi e gli indirizzi per 7 giorni. Per decidere con calma quali regole passare
da `count` a `block`, o quali limiti mettere, servono settimane d'uso vero: le conserva
[`scripts/firewall/monitor.py`](../../scripts/firewall/monitor.py), un programma a parte da tenere
accanto al server. Legge i file del §10.2 e quelli delle regole e tiene tutto in un database per 60
giorni. **Legge soltanto**: non usa la rete, non ha bisogno del token e, se si ferma, bore non se ne
accorge.

```bash
mkdir -p firewall-monitor/data          # accanto al compose; scrivibile dall'utente 1000
curl -fsSL -o firewall-monitor/monitor.py \
  https://raw.githubusercontent.com/manprint/bore/dev/scripts/firewall/monitor.py
```

```yaml
# docker-compose.yml
services:
  bore-firewall-monitor:
    image: python:3.14-alpine
    command: ["python", "/app/monitor.py", "run"]
    restart: unless-stopped
    user: 1000:1000
    network_mode: none
    read_only: true
    cap_drop: ["ALL"]
    security_opt: ["no-new-privileges:true"]
    mem_limit: 128m
    environment:
      RETENTION_DAYS: "60"
      MAX_MB: "300"
      HOME_COUNTRIES: "IT"
    healthcheck:
      test: ["CMD", "python", "/app/monitor.py", "healthy"]
      interval: 2m
      timeout: 20s
      start_period: 1m
    volumes:
      - ./firewall-monitor/monitor.py:/app/monitor.py:ro
      - ./firewall-monitor/data:/data
      - ./firewall-log:/firewall-log:ro
      - ./firewall:/firewall:ro
      - ./logs:/logs:ro        # solo se c'è --webserver-log: serve al riassunto
```

| Variabile | Se manca | Che cosa fa |
|---|---|---|
| `RETENTION_DAYS` | 60 | per quanti giorni si tiene tutto |
| `MAX_MB` | 300 | oltre questa misura toglie i giorni più vecchi, anche prima del tempo |
| `HOME_COUNTRIES` | nessuno | da dove vengono i visitatori onesti (`IT ES`): chi è fermato da lì è messo in evidenza |

**Dopo una quindicina di giorni**, chiedi il riassunto:

```bash
docker compose exec bore-firewall-monitor python /app/monitor.py report --days 15
```

- **TO LOOK AT** elenca chi è stato fermato ma forse era onesto: guarda qui per primo.
- **WAF** dice, sito per sito, che cosa ha segnato ogni regola e come ha risposto il sito. Una tua
  richiesta normale a cui il sito ha risposto bene (200) andrebbe persa con la regola in `block`:
  lasciala in `count`, o fai un'eccezione (§7.4). Le altre si possono mettere in `block`.
- **How fast** dà il massimo di richieste al minuto di ogni indirizzo ammesso: un `rate-limit` va
  messo ben sopra quel numero.
- Il resto dice chi arriva, chi insiste, che cosa cerca, chi è bannato, e quali regole c'erano.

`status` dice da quando raccoglie e quanto occupa; `sql "SELECT ..."` fa una domanda al database, in
sola lettura (tabelle `events`, `hours`, `visitors`, `bans`, `rules`, `minutes`).

- Le righe che bore ha già scritto sono prese tutte alla prima partenza. Un riavvio, suo o di bore,
  e la rotazione dei file non fanno perdere né contare due volte niente. Se resta spento a lungo
  perde soltanto ciò che bore ha nel frattempo cancellato.
- Il database contiene gli **indirizzi IP dei visitatori**, come `firewall.log`.
- Non misura le prestazioni: né i tempi di risposta né la memoria.

---

## 11. Il comando `bore firewall`

### 11.1 `check`: controllare i file

```yaml
# vhosts/shop.yml
allow: [country:IT]
```

```yaml
# control.yml
mode: monitor
allow: [country:IT]
```

```console
$ bore firewall check
control.yml: valid, only watches (mode: monitor)
vhosts/shop.yml: valid
countries: ...
attackers: ...
scanners: ...
ddos: none
```

La cartella è quella di `BORE_FIREWALL_DIR`, o si scrive: `bore firewall check ./firewall`.
Il codice di uscita è 0 solo se tutto è giusto, comodo in uno script:

```bash
bore firewall check ./firewall && rsync -a ./firewall/ server:/srv/bore/firewall/
```

### 11.2 `check`: chiedere di un visitatore

Con `--ip` e una destinazione, dice che cosa succederebbe. È la stessa funzione che usa il
server.

| Opzione | Destinazione |
|---|---|
| `--vhost NOME` | un sito |
| `--port N` | una porta |
| `--secret ID`, `--vpn ID`, `--jump ALIAS` | un tunnel |
| `--control`, `--admin`, `--fastlink`, `--webtransfer` | il resto |

Per i siti si può descrivere la richiesta, come con `curl`: `--path`, `-X` (metodo), `-H`
(header, ripetibile), `--body` (testo, o `@file`).

```yaml
# vhosts/shop.yml
waf: { core: block, known-bad-inputs: count }
```

```console
$ bore firewall check --vhost shop --ip 203.0.113.9 --path '/?pagina=../segreti.txt'
203.0.113.9 (IT) to vhost shop for GET /?pagina=../segreti.txt: REFUSED with 403
  rule: GenericLFI_QUERYARGUMENTS
  file: vhosts/shop.yml
  waf: GenericLFI_QUERYARGUMENTS (block, CRS 930110): ../
$ bore firewall check --vhost shop --ip 203.0.113.9 -H 'User-Agent: ${jndi:ldap://example.com/a}'
203.0.113.9 (IT) to vhost shop for GET /: allowed
  file: vhosts/shop.yml
  waf: Log4JRCE_HEADER (count, CRS 944150): ${jndi
```

Il comando legge i file, non parla con il server: non sa chi è bannato adesso né quante
richieste ha fatto. Quello lo sa *Who gets in?* nella dashboard. Esce con codice 1 se il
visitatore sarebbe rifiutato.

### 11.3 `update` e `rules`

`bore firewall update` scarica paesi e liste: vedi la [sezione 12](#12-paesi-e-liste-sempre-aggiornati).
`bore firewall rules` elenca le 46 regole del WAF.

---

## 12. Paesi e liste sempre aggiornati

| File | Che cosa contiene | Da dove viene |
|---|---|---|
| `country.mmdb` | il paese di ogni indirizzo | [DB-IP Lite](https://db-ip.com/db/lite.php), una volta al mese |
| `reputation/attackers.txt` | chi attacca | [IPsum](https://github.com/stamparm/ipsum) (indirizzi presenti in almeno 3 liste nere) e [Spamhaus DROP](https://www.spamhaus.org/drop/) (reti in mano a criminali) |
| `reputation/scanners.txt` | chi scandaglia Internet | [Maltrail](https://github.com/stamparm/maltrail) |
| `reputation/ddos.txt` | chi fa attacchi DDoS | solo tu |

> **`ddos.txt` che manca non vuol dire niente protezione dai DDoS.** È solo un elenco di indirizzi
> facoltativo, e nessuno ne pubblica uno affidabile: per questo nella dashboard si legge
> *no list, as nobody publishes a reliable one*. Che cosa protegge davvero è nella
> [sezione 16](#16-che-cosa-il-firewall-non-fa).

Il server li cerca prima nella cartella del firewall, poi in quella di `--firewall-data`
(`BORE_FIREWALL_DATA`). L'immagine Docker ha i suoi in `/usr/share/bore`, del giorno in cui
è stata costruita, e la variabile è già impostata. Spamhaus non permette di ridistribuire la
sua lista: nell'immagine non c'è, la scarica il tuo server.

**Aggiornare a mano:**

```bash
bore firewall update /etc/bore/firewall
```

```text
country.mmdb: DBIP-Country-Lite, of 2026-12-01
reputation/attackers.txt: 22594 networks from IPsum and Spamhaus DROP
reputation/scanners.txt: 24107 networks from Maltrail
```

**Aggiornare da soli, con Docker Compose**, accanto al server:

```yaml
# docker-compose.yml
services:
  bore-firewall-update:
    image: ghcr.io/manprint/bore:v2.2.0
    command: ["firewall", "update", "/firewall", "--every", "1d"]
    volumes:
      - ./firewall:/firewall
    restart: unless-stopped
```

La cartella deve essere scrivibile dall'utente 1000 (`sudo chown -R 1000:1000 firewall`). Il
server la può tenere in sola lettura, e prende i file nuovi da solo.

**Aggiornare da soli, senza Docker**, con cron:

```bash
echo '17 4 * * * root /usr/local/bin/bore firewall update /etc/bore/firewall' | sudo tee /etc/cron.d/bore-firewall
```

- Un file è sostituito solo da uno **buono**, in un colpo solo. Se il download fallisce, è
  rovinato o si è svuotato, resta quello di prima e il comando lo dice.
- **I file che hai messo tu non vengono toccati**: né un database di un altro produttore
  (per esempio GeoLite2 di MaxMind), né una lista scritta a mano. Per farli gestire a bore,
  cancellali.
- Le liste vengono richieste al massimo una volta l'ora, come chiedono i loro autori.
- Un server senza Internet può ricevere i file copiandoli: il formato di una lista è un
  indirizzo o una rete per riga, con `#` per i commenti. Ogni rilascio ha anche un archivio
  pronto, `bore-firewall-data.tar.gz`.

La dashboard dice quanto sono vecchi, e avvisa quando è ora di aggiornarli. Le **regole** del
WAF invece fanno parte di bore: si aggiornano con lui.

---

## 13. Ricette per la produzione

Ogni ricetta è un file completo. Aggiungi `mode: monitor` in cima finché non sei sicuro.

### 13.1 Server usato solo da Italia e Spagna

```yaml
# lists.yml
server-esteri: [192.0.2.10, 192.0.2.11]
```

```yaml
# control.yml
allow: [country:IT, country:ES, private, list:server-esteri]
ban: { after: 10, within: 10m, for: 1h, except: [private] }
```

In `server-esteri` vanno le tue macchine in altri paesi che aprono tunnel: senza, i loro
tunnel cadono. Per trovarle, resta in `monitor` un giorno e guarda gli eventi di `control`.

### 13.2 Dashboard solo per chi amministra

```yaml
# admin.yml
allow: [203.0.113.10, private]
status: 404
ban: { after: 3, within: 10m, for: 1d, except: [203.0.113.10] }
```

### 13.3 Sito pubblico con WAF

```yaml
# vhosts/www.yml
waf:
  ip-reputation: block
  known-bad-inputs: block
  core:
    action: block
    rules:
      SizeRestrictions_BODY: count
rate-limit: { requests: 600, per: 1m }
ban: { after: 30, within: 5m, for: 1h }
```

### 13.4 Sito aziendale: solo Italia, amministrazione nascosta

```yaml
# lists.yml
ufficio: [203.0.113.0/28]
```

```yaml
# vhosts/gestionale.yml
allow: [country:IT, list:ufficio]
paths:
  - path: /admin
    allow: [list:ufficio]
    status: 404
  - path: /login
    rate-limit: { requests: 10, per: 1m, except: [list:ufficio] }
  - path: /.well-known/acme-challenge
    allow: [any]
waf:
  ip-reputation: block
  known-bad-inputs: block
  core: { action: block, rules: { SizeRestrictions_BODY: count } }
ban: { after: 20, within: 10m, for: 1h, except: [list:ufficio] }
```

### 13.5 API chiamata da macchine

```yaml
# vhosts/api.yml
waf:
  known-bad-inputs: block
  core:
    action: block
    rules:
      NoUserAgent_HEADER: disabled
      SizeRestrictions_BODY: count
      GenericRFI_BODY: count
rate-limit: { requests: 1000, per: 1m }
paths:
  - path: /v1/token
    rate-limit: { requests: 20, per: 1m }
ban: { after: 50, within: 10m, for: 30m }
```

### 13.6 RustDesk

I client chiamano `/api/heartbeat` ogni pochi secondi e senza `User-Agent`.

```yaml
# vhosts/rustdesk.yml
allow: [country:IT]
waf:
  ip-reputation: block
  known-bad-inputs: block
  core:
    action: block
    rules:
      NoUserAgent_HEADER: disabled
      SizeRestrictions_BODY: count
```

### 13.7 Cloud personale: Nextcloud, Seafile, dufs

File grandi, WebDAV, nomi di file di ogni tipo.

```yaml
# vhosts/cloud.yml
allow: [country:IT]
waf:
  ip-reputation: block
  known-bad-inputs: { action: block, rules: { PROPFIND_METHOD: disabled, ExploitablePaths_URIPATH: count } }
  core:
    action: block
    rules:
      SizeRestrictions_BODY: count
      RestrictedExtensions_URIPATH: count
      RestrictedExtensions_QUERYARGUMENTS: count
      GenericLFI_BODY: count
      CrossSiteScripting_BODY: count
```

### 13.8 SSH o database su una porta pubblica

```yaml
# ports/2222.yml
allow: [203.0.113.0/24]
rate-limit: { requests: 10, per: 1m }
ban: { after: 5, within: 10m, for: 1d }
```

### 13.9 Sviluppo: mostrare un sito a un cliente

```yaml
# lists.yml
cliente: [203.0.113.77]
sviluppo: [203.0.113.10, private]
```

```yaml
# vhosts/anteprima.yml
allow: [list:cliente, list:sviluppo]
status: 404
```

### 13.10 Tutto chiuso, tranne ciò che apri

```yaml
# vhosts/_default.yml
deny: [any]
```

```yaml
# ports/_default.yml
deny: [any]
```

```yaml
# vhosts/www.yml
allow: [any]
```

Un vhost o una porta nuovi nascono chiusi, finché non scrivi il loro file. Attenzione:
vale anche per i link di `bore transfer link`.

### 13.11 Fuori un paese, o una rete

```yaml
# vhosts/_default.yml
deny: [country:KP, continent:AN, 198.51.100.0/24]
```

### 13.12 Manutenzione: solo io

```yaml
# vhosts/shop.yml
allow: [203.0.113.10]
status: 404
```

Chi era collegato viene staccato subito. Per riaprire, rimetti il file di prima.

### 13.13 Un file da scaricare solo in ufficio

```yaml
# fastlink.yml
allow: [203.0.113.0/24, private]
```

### 13.14 La stessa cosa dietro Cloudflare

Metti le [reti di Cloudflare](https://www.cloudflare.com/ips/) in `trusted_proxies`
([sezione 9](#9-dietro-un-proxy-o-una-cdn)). Poi i file sono gli stessi. Per impedire di
raggiungere il sito saltando Cloudflare, usa il firewall della macchina sulle porte 80 e
443: bore vede il visitatore vero e non può distinguere le due strade.

---

## 14. Se qualcosa non va

**Un visitatore onesto è bloccato.** *Firewall → Events*, cerca il suo indirizzo: la colonna
*Rule* dice quale regola lo ferma.

| La regola dice | Allora |
|---|---|
| `not in allow` | non è nell'elenco: aggiungi il suo indirizzo o il suo paese |
| `/admin not in allow` | idem, ma nell'`allow` di quel path |
| `deny ...` | toglilo da quel `deny`, o restringilo |
| un nome come `CrossSiteScripting_BODY` | è il WAF: vedi le [eccezioni](#74-le-eccezioni) |
| `rate-limit ...` | alza il limite, o aggiungilo a `except` |
| `ban for ...` | aggiungilo a `except`; poi guarda **perché** era stato rifiutato prima |
| `the file of its rules is not valid` | correggi il file: `bore firewall check` dice la riga |
| `paths: this port takes HTTP requests only` | la porta ha `paths` ma il servizio non è HTTP, o fa HTTPS da sé |

**Ho cambiato un file e non succede niente.** `bore firewall check` dice se è valido. Se il
server è in Docker, controlla di aver montato **la cartella** e non i singoli file: molti
editor salvano creando un file nuovo, e il container continuerebbe a vedere il vecchio.

**Il server non parte: `the firewall directory (--firewall-dir)`.** La cartella non esiste o
non è leggibile dall'utente del server (1000 nel container).

**`cannot write the firewall log`.** La cartella dei log non è scrivibile:
`sudo chown 1000:1000 firewall-log`.

**Un client bore non si collega più, e il server non gli dice perché.** `control.yml` chiude
la connessione prima di qualsiasi messaggio: il client scrive `connection closed before
authentication`. Guarda gli eventi di `control`.

**Tutti i visitatori hanno lo stesso indirizzo.** C'è un proxy davanti, o Docker lo
nasconde: [sezione 9](#9-dietro-un-proxy-o-una-cdn).

**Un caricamento si ferma con `403`.** `SizeRestrictions_BODY` in `block` rifiuta ogni
contenuto oltre 8 KB: mettila in `count`.

**`country:... needs`, o `needs lists of addresses`.** Mancano i dati: `bore firewall update`.

**Voglio spegnere tutto, subito.** Togli `BORE_FIREWALL_DIR` e riavvia. Oppure, senza
riavviare, aggiungi `mode: monitor` ai file.

---

## 15. Prestazioni

Senza la cartella non c'è nessun controllo da fare: il codice è quello di prima. Ecco le
misure di un vhost, con i programmi delle immagini Docker, su un PC (server, sito e client
sulla stessa macchina, una richiesta alla volta):

| | Tempo per richiesta | CPU del server per richiesta |
|---|---|---|
| bore 1.7.1 | 29,1 µs | 12,3 µs |
| 2.0.0, senza firewall | 28,9 µs | 12,3 µs |
| indirizzi, paesi e path | 29,4 µs | 12,9 µs |
| tutto il WAF in `block` | 31,8 µs | 15,6 µs |

- La **velocità dei trasferimenti** non cambia: si giudica l'inizio di una richiesta, non i
  byte che seguono. Con un file da 8 GB si va da 4,0 a 4,3 GB/s in tutti e tre i casi provati
  (1.7.1, senza firewall, con le regole), con la stessa CPU per GB.
- Su una **porta pubblica** le regole sugli indirizzi non hanno un costo misurabile. Con
  `paths` ogni richiesta va letta: 2 µs in più.
- Un server con la CPU al limite, sommerso di piccole richieste, ne serve il 7% in meno con
  tutto il WAF; in casi sfavorevoli circa il 25%.
- Anche una richiesta fatta apposta per far lavorare il WAF costa poco: circa 1 ms per il
  contenuto, 9 ms nel caso peggiore.
- Contare chi arriva, per la scheda *Vhosts* della dashboard, costa circa 0,3 µs di CPU per
  richiesta, che la tabella non comprende.
- La reputazione e i paesi costano 0,1 µs per connessione, qualunque sia la lunghezza delle
  liste.

---

## 16. Che cosa il firewall non fa

- **Non sostituisce gli aggiornamenti** delle applicazioni, né una password robusta. Un WAF
  riconosce gli attacchi noti, non quelli mirati.
- **Non guarda dentro ciò che è cifrato** da altri: tunnel segreti, VPN, una porta che fa
  HTTPS da sé.
- **Non ferma un attacco DDoS** che riempie la banda: quello va fermato prima del server, dal
  fornitore della macchina. Contro quelli più piccoli, che cercano di esaurire il server, bore ha
  altre difese. Sempre attive: `--max-conns`, 10 secondi al massimo per l'handshake TLS, 256
  handshake QUIC in attesa al massimo, e chi non dice che cosa vuole è il primo a essere chiuso
  quando i posti finiscono. Da accendere: `--max-conns-per-tunnel` e `--max-conns-per-ip`. Le
  regole per paese, i `rate-limit` e i ban di questo manuale si aggiungono a quelle.
- Il controllo per paese si aggira con una VPN.
- Il WAF vede i primi 8 KB del contenuto, e nulla di ciò che è compresso o che passa in un
  WebSocket.
- I limiti seguono al massimo 100.000 sorgenti per file. In un attacco da più indirizzi, i
  nuovi non sono limitati; quelli già noti sì.
- Una modifica del file azzera limiti e ban. Un riavvio azzera i limiti e, senza
  `--firewall-log`, anche i ban.
- Un tratto diretto in UDP già aperto tra due client non si può interrompere dal server.

---

## 17. Promemoria

Un file con tutto ciò che un vhost può avere:

```yaml
# vhosts/esempio.yml
mode: enforce                 # o monitor: osserva e basta
status: 403                   # o 404
allow: [country:IT, continent:EU, list:ufficio, private, 203.0.113.0/24, "2001:db8::/32"]
deny: [198.51.100.7]          # vince su allow, e vale anche nei path
rate-limit: { requests: 300, per: 1m, except: [list:ufficio] }
ban: { after: 20, within: 10m, for: 1h, except: [list:ufficio] }
waf:                          # o solo: waf: count
  ip-reputation: block        # block, count, disabled
  known-bad-inputs: block
  core:
    action: block
    rules: { SizeRestrictions_BODY: count, NoUserAgent_HEADER: disabled }
  except: [list:ufficio]
paths:                        # vince il path più lungo
  - path: /admin
    allow: [list:ufficio]     # sostituisce l'allow generale
    status: 404
  - path: /login
    rate-limit: { requests: 10, per: 1m }   # si somma a quello generale
  - path: /editor
    waf: { core: { rules: { CrossSiteScripting_BODY: count } } }
  - path: /pubblico
    allow: [any]
```

```yaml
# lists.yml
ufficio: [203.0.113.10]
```

| | |
|---|---|
| Cartella delle regole | `--firewall-dir`, `BORE_FIREWALL_DIR` |
| Cartella del log | `--firewall-log`, `BORE_FIREWALL_LOG` |
| Dati inclusi | `--firewall-data`, `BORE_FIREWALL_DATA` |
| Controllare i file | `bore firewall check` |
| Che cosa succederebbe a... | `bore firewall check --vhost shop --ip 203.0.113.9 --path /admin` |
| Aggiornare paesi e liste | `bore firewall update` |
| Le regole del WAF | `bore firewall rules` |
