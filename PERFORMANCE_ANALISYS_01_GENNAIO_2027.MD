# Analisi delle prestazioni di bore — 1 gennaio 2027

Versione provata: **2.2.0** (`68fc0bbd`), lo stesso binario che era in produzione.
Modalità provate: Public, Vhost, Secret, Jump Host, VPN, Transfer e gateway `ssh -R`, sul relay e sul
percorso diretto QUIC/UDP. In tutto 998 misure, circa 0,8 TB di traffico.

## 1. In breve

- **bore va bene.** Tra macchine in datacenter il relay porta 3–3,8 Gbit/s su un link che senza bore
  ne fa 4,6. Da casa riempie la linea: 850–950 Mbit/s in download e 600–740 in upload. La latenza
  aggiunta è di pochi decimi di millisecondo.
- **Ho trovato 5 difetti e li ho corretti nel codice.** I due più gravi: i download interrotti
  lasciavano memoria occupata fino a far crollare il tunnel (da circa 3000 a 255 Mbit/s), e la VPN
  multi-client con `--carriers 2` o più restava a zero sul percorso diretto.
- **Le correzioni sono nella versione 2.2.1**, pubblicata e in produzione dalla sera dello stesso
  giorno. I client vanno ancora aggiornati, dove serve (§7).
- **In produzione ho cambiato una sola cosa**, la prima raffica TCP (`initcwnd` da 10 a 30): un
  visitatore nuovo riceve 100 KB in 122 ms invece di 184. Le altre regolazioni provate non davano
  nulla e le ho tolte.
- **I siti reali non hanno avuto errori** durante le prove: 573 giri di controllo su 4 indirizzi, sempre
  la risposta attesa.

## 2. Come ho misurato

| Nome | Che cos'è | Risorse |
|---|---|---|
| **A** | server bore di produzione | 2 vCPU, 1,8 GB RAM |
| **B**, **C** | altre due VM in datacenter, a circa 0,3 ms da A | 6 vCPU ciascuna |
| **Casa** | workstation su fibra domestica, a 30–45 ms da A | linea 935 / 722 Mbit/s verso A |

- Le prove pesanti tra VM usavano una **seconda istanza di bore su A**, con la stessa immagine, la
  stessa configurazione e gli stessi limiti della produzione. Le prove da casa usavano la produzione,
  tranne dove è scritto.
- **Giù** = dal servizio pubblicato verso chi lo usa; **su** = il contrario. `×4` = 4 flussi insieme.
- p50 e p95: metà e 95 % delle richieste stanno sotto quel tempo.
- Una prova di banda dura circa 4–8 secondi. Molti casi sono stati misurati una volta sola, e tra una
  prova e l'altra i valori oscillano di circa il 10 %: differenze più piccole non contano. I
  confronti che hanno deciso una scelta sono ripetuti e alternati, e dove è così lo dico.

**Il link senza bore** (Mbit/s, ×1 / ×4):

| Tratto | Giù | Su |
|---|---|---|
| A – B | 4523 / 4646 | 4108 / 4027 |
| A – C | 4598 / 4633 | 4224 / 4989 |
| A – Casa | 897 / 935 | 654 / 722 |

## 3. Risultati tra VM (servizio su B, client su C)

### 3.1 Public, Vhost, Secret — bore 2.2.0

Banda in Mbit/s, giù / su. Mediana quando c'è più di una prova.

| Modalità | ×1 | ×4 | ×16 |
|---|---|---|---|
| Public, relay | 1914 / 3081 | 3046 / 3273 | 3027 / 3028 |
| Public, relay, `--carriers 4` | 1991 / 2933 | 3325 / 3541 | 3279 / 3324 |
| Public, QUIC | 1363 / 974 | 1248 / 1000 | 1261 / 980 |
| Vhost HTTPS, relay | 2114 / 2185 | 3028 / 2878 | 3093 / 3032 |
| Vhost HTTPS, relay, `--carriers 4` | 2696 / 2400 | 3496 / 3454 | 3320 / 3289 |
| Vhost HTTPS, QUIC | 1404 / 1015 | 1402 / 984 | 1355 / 912 |
| Secret, relay | 2282 / 1617 | 2858 / 2874 | 3069 / 3038 (*) |
| Secret, relay, `--carriers 4` | 2928 / 1537 | 3370 / 3273 | 3244 / 3519 |
| Secret, QUIC diretto | 1569 / 1193 | 1697 / 1136 | 1378 / 1128 |

(*) L'altra prova ha dato 333: era il difetto 1 (§5).

Latenza in millisecondi, p50 / p95:

| Modalità | Nuova connessione | Andata e ritorno | 16 file da 100 KB insieme |
|---|---|---|---|
| Public, relay | 1,20 / 1,38 | 0,55 / 0,67 | 7,7 / 42 |
| Public, QUIC | 1,14 / 1,41 | 0,59 / 0,71 | 10,1 / 43 |
| Vhost HTTPS, relay | 8,9 / 10,9 (con TLS) | 0,75 / 0,90 | 3,5 / 34 |
| Secret, relay | 1,21 / 1,48 | 0,71 / 0,86 | 4,4 / 34 (`--carriers 4`) |
| Secret, QUIC diretto | **0,68** / 0,88 | **0,38** / 0,48 | 9,4 / 13,5 |

Che cosa se ne ricava:

- **In datacenter il relay è più veloce di QUIC**, fino a 3 volte. QUIC cifra e spedisce ogni pacchetto
  nel programma; TCP lascia il lavoro al kernel. Con QUIC il limite è la CPU, non la rete.
- **Il percorso diretto vince in latenza**, perché non passa da A: 0,38 ms contro 0,71.
- **`--carriers 4` serve con più flussi insieme**: circa il 10–20 % in più.
- La coda a circa 40 ms sui file piccoli **c'è anche senza bore** (42 ms): viene dalla rete.

### 3.2 VPN

Banda in Mbit/s, giù / su; latenza p50.

| Scenario | ×1 | ×4 | Andata e ritorno |
|---|---|---|---|
| Due macchine, diretto | 951 / 1192 | 994 / 1207 | 0,34 ms |
| Due macchine, relay | 686 / 1122 | 752 / 1243 | 0,74 ms |
| Due macchine, relay, `--carriers 4` | 718 / 1076 | 906 / 1174 | 0,73 ms |
| Due macchine, diretto, 4 carrier e 4 code TUN | 870 / 1133 | 848 / 1159 | 0,33 ms |
| Due LAN dietro i gateway, diretto | 598 / 981 | 611 / 1014 | 0,38 ms |
| Due LAN dietro i gateway, relay | 524 / 804 | 569 / 924 | 0,70 ms |
| Due LAN **con la stessa sottorete** (NAT), diretto | 639 / 1027 | 631 / 1086 | 0,35 ms |
| Due LAN con la stessa sottorete (NAT), relay | 493 / 810 | 559 / 832 | 0,76 ms |

Un carrier basta: aggiungere carrier o code TUN non dà guadagni. Il limite è la CPU di chi riceve
(C usava più di 2 core).

**Tre nodi: hub su B, client C e Casa, percorso diretto, `--carriers 2`**

| Caso | bore 2.2.0 | Con le correzioni |
|---|---|---|
| C, giù ×1 / ×4 | 706 / 211 | 898 / **905** |
| C, su ×1 / ×4 | 1097 / 981 | 1138 / 1152 |
| Casa, giù ×1 / ×4 | 837 / **25** | 772 / **895** |
| Casa, su ×1 / ×4 | 515 / 589 | 524 / 673 |
| C + Casa insieme, giù | 428 + 592 | 592 + 879 |
| C + Casa insieme, su | 602 + 258 | 954 + 658 |
| Latenza di C | 0,74 ms | 0,32 ms |

I client restano isolati tra loro: nessun pacchetto passa da C a Casa o viceversa.

### 3.3 Transfer

Mbit/s. Stock = 2.2.0.

| Dati | B → C diretto | B → C relay | C → B diretto | C → B relay |
|---|---|---|---|---|
| 1 file da 4 GiB | 1213 | 1920 | 981 | 2703 |
| 1024 file da 1 MiB | 1494 | 2655 | – | – |
| 10240 file da 8 KiB in 20 cartelle | 189 | 209 | 278 | 381 |

- Tutti i trasferimenti sono finiti senza errori. Con il binario corretto ho confrontato anche gli
  SHA-256 dei file, calcolati fuori da bore, nei 6 casi B → C: identici.
- Con le correzioni i 1024 file sul relay passano da 2655 a **3063** (+15 %, 3 prove alternate per
  parte); il diretto non cambia.

### 3.4 SSH: Jump Host e gateway `ssh -R`

Mbit/s, giù / su. Con `ssh -R` il client OpenSSH arriva al limite di un core.

| Modalità | ×1 | ×4 |
|---|---|---|
| Jump Host, relay | 1666 / 1182 | 2129 / 1875 |
| Jump Host, relay, `--carriers 4` | 1591 / 1345 | 1897 / 1923 |
| Jump Host, QUIC | 1050 / 826 | – |
| `ssh -R`, tunnel pubblico | 1449 / 2053 | 681 / 2194 |

## 4. Risultati da casa (bore 2.2.0)

Banda in Mbit/s, latenza p50 in ms.

**Uso da casa un servizio che sta su B (produzione)**

| Modalità | Giù ×1 / ×4 | Su ×1 / ×4 | Andata e ritorno | 16 file da 100 KB |
|---|---|---|---|---|
| Public, relay | 946 / 948 | 602 / 715 | 32,8 | 178 |
| Public, QUIC | 942 / 923 | 606 / 705 | 37,5 | 178 |
| Vhost HTTPS, relay | 843 / 931 | 588 / 733 | 35,3 | 52 |
| Vhost HTTPS, QUIC | 939 / 923 | 558 / 707 | 34,2 | 46 |
| Secret, relay | 939 / 898 | 605 / 719 | 35,7 | 36,5 |
| **Secret, QUIC diretto** | 875 / 874 | **740** / 740 | 34,4 | **34,8** |

**Pubblico un servizio che sta a casa**

| Modalità | Chi lo usa | Giù ×1 / ×4 | Su ×1 / ×4 |
|---|---|---|---|
| Public, relay | C (server di prova) | 615 / 720 | 904 / 915 |
| Public, QUIC | C (server di prova) | 600 / 670 | 773 / 855 |
| Vhost HTTPS, relay | C (server di prova) | 717 / 716 | 817 / 916 |
| Vhost HTTPS, QUIC | C (server di prova) | 711 / 692 | 751 / 829 |
| Secret, relay | B (produzione) | 624 / 712 | 868 / 1023 |
| Secret, QUIC diretto | B (produzione) | 737 / 680 | 832 / 836 |

**VPN, Jump Host e Transfer tra casa e B (produzione)**

| Modalità | Giù ×1 / ×4 | Su ×1 / ×4 |
|---|---|---|
| VPN, relay | 794 / 753 | 526 / 574 |
| VPN, diretto | 882 / 894 | 688 / 165 (*) |
| VPN, diretto, `--carriers 4` | 339 (*) / 880 | 597 / 681 |
| VPN verso la LAN dietro B, diretto | 880 / 397 (*) | 622 / 682 |
| Jump Host, relay | 470 / 846 | 366 / 686 |
| Jump Host, QUIC | 393 / 693 | 332 / 640 |

(*) Pause a zero: è il difetto 5 (§5), ora corretto.

| Transfer | Casa → B diretto | Casa → B relay | B → Casa diretto | B → Casa relay | Senza bore |
|---|---|---|---|---|---|
| 1 file da 1 GiB | 653 | 555 | 799 | 833 | `scp`: 449 andata, 438 ritorno |
| 1024 file da 1 MiB | 673 | 547 | 715 | 855 | `scp`: 45 |
| 10240 file da 8 KiB | 264 | 146 | 175 | 198 | `tar` via ssh: 412 |

Con file grandi e medi `bore transfer` batte `scp`; con i medi di circa 15 volte. Con migliaia di file
minuscoli `tar` via ssh resta più veloce.

## 5. Difetti trovati e corretti

Ogni correzione è stata verificata sul campo, su queste stesse macchine.

### Difetto 1 — Un download interrotto lasciava memoria occupata (relay: Public, Vhost, Secret)

Se chi scarica chiude a metà, la libreria del multiplexer (yamux) non avvisava l'altro lato. Chi
mandava restava in attesa per sempre, con fino a 16 MiB occupati per connessione.

- **Prova:** dopo 16 download interrotti su B restavano 16 connessioni in `CLOSE-WAIT` e 16 in
  `FIN-WAIT-2`, con 89 372 pagine di memoria TCP (circa 350 MiB). Gli upload successivi scendevano da
  circa 3000 a 255 Mbit/s e non si riprendevano.
- **Dopo:** zero connessioni rimaste in tutte e tre le modalità. Con QUIC il difetto non c'era.
- **Dove:** `crates/yamux` (copia corretta della libreria, `PATCH.md` spiega la modifica).

### Difetto 2 — Una connessione singola non accelerava sui link molto veloci

Sotto 1 ms di distanza la finestra del multiplexer restava ferma al valore iniziale.

| Flussi (Public, relay; mediana di 3 giri alternati) | Prima | Dopo |
|---|---|---|
| Giù ×1 | 1853 | **2969** (+60 %) |
| Giù ×4 | 2798 | 3203 (+14 %) |
| Su ×1 | 3148 | 3286 |
| Su ×4 | 3177 | 3357 |

Con i difetti 1 e 2 corretti, sul relay a un flusso Secret passa da 2282 / 1617 a 3198 / 2726 e Vhost
in discesa da 2114 a 2974. Da casa non cambia nulla: lì il limite è la linea.

### Difetto 3 — VPN: `--forward-accept` non funzionava se il gateway era il `.1` della LAN

Le regole finivano sull'interfaccia sbagliata (`lo`) e la LAN non era raggiungibile. È il caso più
comune, quello di un router.

- **Prova:** prima 100 % di pacchetti persi; dopo 0 %, con 663 Mbit/s giù e 651 su.

### Difetto 4 — VPN multi-client: con `--carriers 2` o più il percorso diretto restava a zero

L'hub accettava una sola delle connessioni dirette del client. Il client vedeva le altre morire,
tornava sul relay, riprovava, e così via.

- **Prova:** 0 Mbit/s per 64 secondi su 64, con il log che alterna `upgraded to direct path` e
  `direct path lost`. Dopo: 881 Mbit/s costanti.
- **Nel frattempo**, con la 2.2.0: usare `--carriers 1` sui client di un hub (884 Mbit/s, stabile).

### Difetto 5 — VPN diretta da casa: pause di 3–5 secondi a zero

Capitava in circa una prova su quattro, mai sul relay. QUIC scambiava alcune perdite normali per un
limite della rete e riduceva la dimensione dei pacchetti a 1200 byte. L'interfaccia VPN se ne
accorgeva tardi, o mai se succedeva a un carrier diverso dal primo, e intanto tutti i pacchetti grandi
venivano scartati.

- **Prova:** nel log due carrier su quattro con `black_holes=1` e `quic_mtu=1200`, mentre
  l'interfaccia restava a 1414.
- **Dopo:** 14 prove di fila senza un secondo a zero; giù ×4 da circa 400 a 827–862 Mbit/s. Il log
  mostra che QUIC continua a sbagliarsi, ma adesso non ha più effetto.
- Ora anche l'hub adatta l'interfaccia al client con il limite più basso: prima non lo faceva.

### Controlli

- Ogni difetto ha un test automatico nuovo. Per tutti e cinque ho verificato che il test fallisce
  senza la correzione; per il 4 con il programma 2.2.0 pubblicato, su una rete simulata.
- Nessuna regressione misurata: con il binario finale ho rifatto Public, Vhost, Secret, VPN, hub e
  Transfer tra VM.
- Formattazione e clippy puliti, anche per Windows, macOS e Android (controllo del codice, senza
  eseguirlo). Suite completa: **1927 test passati, 0 falliti**.
- Le 12 suite su rete simulata passano tutte: VPN, Secret, Public, Vhost, gateway SSH, caduta e
  ripresa della linea, trasferimenti, console.
- Due test fallivano ogni tanto per difetti **dei test**, non di bore, e li ho corretti:
  - `t_web_cli` (`Address already in use`): un processo lanciato da un altro test teneva occupata per
    meno di un millisecondo la porta appena chiusa. Riprodotto 381 volte su 2000, poi 0 su 2000.
  - la ripresa di un trasferimento interrotto: contava anche i pezzi ancora in viaggio. Con il codice
    originale falliva 8 volte su 60, ora 0 su 60.

## 6. Regolazioni provate

| Regolazione | Esito | Decisione |
|---|---|---|
| **`initcwnd` 10 → 30 su A** | vedi sotto | **applicata in produzione** |
| `initcwnd` 50 | solo 4–8 % meglio di 30 | no: raffiche più grandi per poco guadagno |
| Buffer UDP a 16 MiB su un **client** Linux | upload QUIC +8 %, nessun errore di invio | consigliata, non applicata |
| QUIC con cubic o newreno invece di bbr | nessun guadagno | no |
| Budget UDP a 1 GiB | nessun guadagno oltre il rumore | no |
| RPS (pacchetti divisi tra le CPU) su A | nessun guadagno | no |
| Coda `fq`, TCP cubic su A | nessun guadagno oltre il rumore | no |
| Blocchi del multiplexer da 128 KiB | giù +69 %, ma su −19 % | no: il difetto 2 corretto dà lo stesso senza perdere |

**`initcwnd`**, client a 35 ms, connessioni nuove, p50 in ms (3 giri alternati):

| Dati | 10 (prima) | 30 (adesso) |
|---|---|---|
| 30 KB | 119 | **77** |
| 100 KB | 184 | **122** |
| 300 KB | 241 | **184** |
| 100 KB in HTTPS | 246 | **198** |

- **File:** `/etc/systemd/network/10-netplan-all-en.network.d/bore-initcwnd.conf`.
- **Per tornare indietro:** togliere il file e riavviare la macchina.
- Fino al prossimo riavvio A mostra due rotte predefinite uguali; quella in uso è la prima, con
  `initcwnd 30`. Non ho ricaricato la rete per non rischiare un'interruzione.
- La guida di deploy (§5) è aggiornata.

## 7. Che cosa fare adesso

1. **Aggiornare i client alla 2.2.1.** Il server è già aggiornato.
   - Per Public e Vhost, per i difetti 1 e 2, basta il server.
   - Per Secret va aggiornato anche chi usa il tunnel.
   - Per la VPN vanno aggiornate le due parti.
2. **Fino ad allora**, sui client di un hub VPN usare `--carriers 1`.
3. **Scegliere la modalità:**

| Situazione | Consiglio |
|---|---|
| Da casa verso un servizio privato | Secret con `--udp`: latenza più bassa e upload migliore |
| Tra macchine in datacenter, molta banda | relay con `--carriers 4` |
| Tra macchine in datacenter, latenza minima | Secret o VPN con il percorso diretto |
| VPN | diretto, 1 carrier |
| Transfer tra datacenter | relay |
| Transfer da casa | diretto per mandare; per ricevere si equivalgono |

4. Sui client Linux che usano `--udp`, portare `net.core.rmem_max` e `net.core.wmem_max` a 16777216.

## 8. Che cosa resta aperto

- **Raffiche di connessioni nuove dalla stessa macchina.** Con 16–64 connessioni aperte insieme,
  ogni tanto alcune scadono. Succede anche **senza bore**: 3 prove su 6 con 6–9 errori su 200. Sul
  server nessuna coda piena. La causa è fuori da bore; non l'ho identificata.
- **QUIC continua a ridurre i pacchetti per errore** dopo una raffica di perdite. Costa fino al 20 % di
  pacchetti in più per alcuni secondi; ora riprova dopo 5 secondi invece di 60.
- **Non ho misurato:** il transfer dal browser, il fast link, macOS, Windows e Android.

## 9. Stato delle macchine

- **B e C:** rete e firewall identici a prima (confronto automatico prima/dopo); nessun file rimasto.
- **A:** tolti l'istanza di prova, i file e le righe di log delle mie prove. Resta solo `initcwnd`.
  I dati del firewall contengono ancora il traffico di oggi: l'orario da escludere è annotato nella
  parte privata della guida.
- **Produzione:** durante le prove sempre la 2.2.0, mai riavviata. Poi aggiornata alla 2.2.1: il
  server ha ripreso a rispondere dopo 1,3 secondi e i 5 siti funzionano come prima.
