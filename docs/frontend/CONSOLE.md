# La console di bore, sezione per sezione

Guida per chi usa la pagina `/admin/status`: che cosa mostra ogni sezione, da dove viene ogni
numero e che cosa vuol dire quando sembra strano. È scritta per la versione 2.2.0.

Per come è fatta dentro: [`ADMIN_DASHBOARD.md`](ADMIN_DASHBOARD.md) e
[`ADMIN_SECTIONS.md`](ADMIN_SECTIONS.md). Per il firewall:
[`../firewall/MANUALE.md`](../firewall/MANUALE.md).

- [1. Entrare](#1-entrare)
- [2. Regole valide ovunque](#2-regole-valide-ovunque)
- [3. Overview](#3-overview)
- [4. Public](#4-public)
- [5. Secret](#5-secret)
- [6. Jump Hosts](#6-jump-hosts)
- [7. Vhost](#7-vhost)
- [8. VPN](#8-vpn)
- [9. Firewall](#9-firewall)
- [10. Certificates](#10-certificates)
- [11. Configuration](#11-configuration)
- [12. Metrics](#12-metrics)
- [13. Le stesse cose in JSON](#13-le-stesse-cose-in-json)
- [14. Domande frequenti](#14-domande-frequenti)

---

## 1. Entrare

La console c'è solo se il server è avviato con `--admin-token` (almeno 32 caratteri). Sta sulla
stessa porta dei client, `https://bore.example.com/admin/status`, e chiede il token una volta per
scheda del browser. **È di sola lettura:** da qui non si cambia e non si chiude niente.

Se la cartella del firewall ha un file `admin.yml`, la pagina si apre solo a chi quel file lascia
entrare. Troppi token sbagliati possono far bandire il proprio indirizzo: lo dice la sezione
Firewall, e scade da sé.

---

## 2. Regole valide ovunque

**Quando è stata letta.** In alto a destra c'è l'ora dell'ultima lettura e ogni quanto si ripete:
30 secondi, 60 per i certificati, 5 per il firewall. La configurazione si legge una volta sola.

**Il dettaglio.** Un clic su una riga, o su un lato di una VPN, apre tutto ciò che il server sa di
quel client, diviso per argomento. Una voce che non riguarda quel tunnel non c'è: se manca non è
zero e non è *No*. Un trattino `—` vuol dire *non impostato* o *non lo sa nessuno*.

**Client Version.** La versione dichiarata dal client. *older* e *newer* la confrontano con quella
del server. Per chi arriva con `ssh` c'è il nome del suo programma. Un client più vecchio della
1.5.0 è *not reported*: funziona, ma non lo dice.

**Path**, la strada dei dati:

| Si legge | Vuol dire |
|---|---|
| `direct` verde | in UDP, la strada più veloce |
| `relay` grigio | in TCP, attraverso il server. Nessuno ha chiesto UDP: è normale |
| `relay` arancione | è stato chiesto UDP, ma adesso si passa in TCP. **Funziona tutto**, solo un po' meno veloce su linee lente o disturbate |
| `relay (3 fallbacks)` | come sopra, con quante connessioni volevano UDP e sono passate in TCP |
| `unknown` | ha chiesto UDP e non ha ancora servito nessuna connessione |

Se è il server a non avere più posto per le connessioni UDP, l'etichetta (puntatore sopra) e il
dettaglio lo dicono: *the server has no place left for UDP: --udp-memory-budget is full* (§14).

**TX e RX** sono visti dal server: TX è ciò che il server manda ai visitatori, RX ciò che riceve da
loro. Contano da quando quel client si è collegato, e ripartono quando si ricollega.

**Le etichette.** Fermando il puntatore su un'etichetta colorata si legge che cosa vuol dire.

---

## 3. Overview

Quanti tunnel ci sono adesso, di ogni tipo: un clic sul riquadro porta alla sezione. *Secret
Tunnels* conta gli id, non chi li usa. *SSH Gateway* dice quanti tra tutti sono stati aperti con un
semplice comando `ssh`.

Sotto: quali servizi sono accesi e su quali porte.

---

## 4. Public

Le porte del server che portano a un programma di un client (`bore local`, o `ssh -R` con una
porta). Una riga per porta.

*Leads To*, nel dettaglio, è l'indirizzo **visto dal client**: `localhost:8000` è la sua macchina,
non il server. *Most Connections* è il limite in vigore: il più basso tra quello del client e
quello del server.

---

## 5. Secret

I tunnel che si raggiungono solo conoscendo l'id: una scheda per id, con chi offre il servizio
(*Provider*) e chi lo usa (*Consumer*).

- Il provider somma ciò che hanno usato tutti i suoi consumer.
- Il provider non ha una strada: ne ha una ogni consumer. Per questo la sua colonna *Path* è `—`.
- **Se il consumer è `direct`, TX e RX restano a zero**: i dati vanno da un client all'altro senza
  passare dal server, che non può contarli. È giusto così.
- Con `relay` arancione, il dettaglio dice perché: `no udp-capable provider registered` (l'altro
  lato non ha chiesto UDP) oppure `no direct path yet: bore keeps trying`.

---

## 6. Jump Hosts

Le macchine raggiungibili con `ssh -J`. *Carriers* `2/2` sono le connessioni aperte su quelle
chieste. Non si vedono mai i nomi utente né le credenziali.

---

## 7. Vhost

I siti con un nome proprio. Nel dettaglio, le due tabelle *Headers* dicono quali intestazioni
aggiunge bore e quando:

| Added | Vuol dire |
|---|---|
| `always` | bore la mette sempre, al posto di quella eventuale |
| `if the site sends none` | bore la mette solo se il sito non manda già la sua |

Nel file dei vhost la seconda si scrive con un punto interrogativo davanti: `"?X-Frame-Options"`.

---

## 8. VPN

Una scheda per collegamento. Due tipi:

- **1:1**, due macchine: i due lati uno accanto all'altro, *Listener* (`bore vpn listen`) e
  *Connector* (`bore vpn connect`).
- **hub**, una macchina con molti client: il lato dell'hub e, sotto, l'elenco dei client, uno per
  riga.

In testa c'è lo stato: `direct`, `relay`, `2 of 3 direct` per un hub, oppure *waiting for the other
side* / *no client yet* se dall'altra parte non è arrivato nessuno.

| Voce | Che cosa dice | Opzione |
|---|---|---|
| Exposes | le reti dietro quella macchina, offerte all'altro lato | `--advertise` |
| Takes | quali di quelle offerte dall'altro ha accettato | `--accept-routes`, `--refuse-routes`, ... |
| MTU | `1350 at first, then as the direct path allows`: parte da lì e poi si adatta da sola; il valore del momento lo sa solo la macchina. `1280, fixed` se è bloccata | `--mtu`, `--pin-mtu` |
| UDP Port | la porta UDP preferita | `--nat-udp-preferred-port` |
| Relay-Only | niente UDP, per scelta | `--relay-only` |
| Forward-Accept | apre il firewall della macchina al traffico inoltrato | `--forward-accept` |
| NAT-Masquerade | chi arriva dalla VPN appare come quella macchina | `--nat-masquerade` |
| Routes by hand | bore non tocca rotte e NAT | `--no-route-manage` |
| x4 carriers, x2 queues | connessioni parallele, code dell'interfaccia | `--carriers`, `--tun-queues` |

Il dettaglio ha anche `--auto-reconnect`, `--stun-server`, `--upnp`, `--try-port-prediction` e
`--nat-udp-release-timeout`. Li dicono i client dalla 2.2.0 in poi: per uno più vecchio c'è scritto
che non li dice tutti.

Il traffico è solo quello passato dal server. Se la VPN è `direct` sono pochi byte: il resto non è
conosciuto.

---

## 9. Firewall

Ha un manuale suo: [`docs/firewall/MANUALE.md`](../firewall/MANUALE.md), sezione 10. In breve:
*Rules* i file e il loro stato, *Vhosts* ogni sito in profondità, *Events* le richieste che hanno
incontrato una regola, *Summary* i grafici, *History* un anno di totali.

---

## 10. Certificates

Per ogni certificato: a che cosa serve, i nomi che copre, la scadenza. Diventa arancione quando
mancano 30 giorni e rosso quando è scaduto. Dopo un rinnovo non serve riavviare: bore rilegge il file.

---

## 11. Configuration

Come è stato avviato il server, per argomento. Sotto ogni nome c'è l'opzione che lo imposta, a
destra a che cosa serve. *no limit* è `0`; `—` è *non impostato*. Di un servizio spento si vede
solo che è spento. Password, token e chiavi non ci sono mai.

Per cambiare un valore si cambia l'opzione e si riavvia. Fa eccezione il file dei vhost, che si
rilegge da sé: le intestazioni e le riserve mostrate qui sono sempre quelle in vigore.

---

## 12. Metrics

Ogni numero dice **now** (adesso) oppure **since start** (da quando il server è partito: a ogni
riavvio riparte da zero).

| Voce | Da sapere |
|---|---|
| Traffic | tra server e visitatori. La scheda di rete ne muove circa il doppio: ogni byte viaggia anche tra il server e il client del tunnel |
| Active Connections | dei visitatori, in tutti i tunnel e i vhost. Un browser ne apre diverse per una pagina |
| Places Taken | i posti di `--max-conns`. Può essere più alto delle connessioni attive: anche ogni client SSH o VPN ne occupa uno. Se si riempie, i nuovi sono rifiutati |
| Auth Failures | client bore con un segreto sbagliato. Le password SSH e i token sbagliati sono tra gli eventi del firewall |
| Conn Rejections | rifiutate per un limite raggiunto. Ciò che rifiuta il firewall è nella sua sezione |
| Tunnels On UDP | quanti usano UDP adesso, tra quelli che l'hanno chiesto |
| Direct Fallbacks | connessioni che volevano UDP e sono passate in TCP. Poche sono normali; se crescono in fretta, da qualche parte UDP è bloccato |
| Direct Slots Free | quante connessioni UDP entrano ancora in `--udp-memory-budget`. A 0 le prossime usano TCP |

**I due grafici** coprono le ultime 24 ore, un quarto d'ora per barra: byte, e connessioni aperte
insieme al massimo. Il tratteggio è il tempo in cui il server non contava: era spento, o più
vecchio della 2.2.0. Con `--firewall-log` un riavvio non li cancella.

*Web Transfer* e *Fast Link* ci sono solo se quei servizi sono accesi.

---

## 13. Le stesse cose in JSON

```shell
TOKEN='...'
curl -s -H "Authorization: Bearer $TOKEN" https://bore.example.com/admin/api/v1/metrics
```

`summary`, `tunnels`, `secret`, `ssh-jump`, `vhost`, `vpn`, `certs`, `config`, `metrics`,
`firewall`: una pagina per sezione.

---

## 14. Domande frequenti

**Un tunnel è `direct` e TX è `0 B`.** È un tunnel segreto o una VPN: i dati non passano dal
server. Per i tunnel pubblici, i vhost e i jump host invece passano sempre dal server, e sono
contati anche in UDP.

**Total TX è tornato a zero.** Il server è stato riavviato. I grafici delle 24 ore restano.

**Metrics dice `0` connessioni e il sito funziona.** È una fotografia di quell'istante: una pagina
si carica in meno di un secondo. Guarda il grafico delle connessioni.

**Un tunnel o un sito resta `relay` arancione e il dettaglio dice `--udp-memory-budget is full`.**
Ogni connessione UDP occupa un posto, e i posti sono quelli di *Configuration → Places In The Memory
Budget*: un client con `--carriers 4` ne prende quattro. Riduci i `--carriers`, oppure alza il budget
se la memoria della macchina lo permette. Appena si libera un posto il client torna in UDP da solo.

**Una VPN resta `relay` arancione.** UDP non passa tra le due macchine. `bore test-udp` su tutte e
due dice quale lo blocca. bore riprova da solo ogni 30 secondi.

**Un client è collegato e la sezione è vuota.** Guarda l'ora in alto a destra: la pagina si
rilegge ogni 30 secondi.
