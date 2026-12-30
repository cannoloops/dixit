# Guida di Dixit

Dixit registra, trascrive e riassume le riunioni sul tuo Mac. Con la configurazione di base audio, trascrizioni, note e riassunti restano sul tuo computer: la rete serve per scaricare i modelli e gli aggiornamenti. Solo se in modalità esperto scegli un provider cloud per il riassunto, il testo della riunione va a quel servizio.

## Requisiti

- Mac con Apple Silicon (M1 o successivo)
- macOS 14.4 o superiore
- circa 10 GB liberi; la RAM del Mac decide il livello dei modelli (vedi «Livello dei modelli»)

## Installazione

1. Scarica `Dixit_<versione>_aarch64.dmg` dall'[ultima versione](https://github.com/cannoloops/dixit/releases/latest).
2. Apri il `.dmg` e trascina **Dixit** in **Applicazioni**.
3. Apri Dixit da Applicazioni.

### «Apple non è in grado di verificare…»

Dixit non è notarizzato da Apple, quindi la prima volta macOS lo blocca con l'avviso *«… non è stata aperta. Apple non è in grado di verificare che … non contenga malware»*. Può succedere già all'apertura del `.dmg`, poi di nuovo al primo avvio dell'app. Da macOS 15 il vecchio «tasto destro › Apri» non basta più. Per sbloccarlo:

1. Nell'avviso premi **Fine**, non «Sposta nel Cestino».
2. Apri **Impostazioni di Sistema › Privacy e sicurezza** e scorri fino a **Sicurezza**.
3. Accanto al messaggio *«… è stato bloccato»* premi **Apri comunque** e conferma con password o Touch ID.
4. Riapri il file. Nel nuovo avviso premi **Apri comunque**.

Se l'avviso compare sia per il `.dmg` sia per l'app, ripeti i passi per entrambi.

In alternativa, dal Terminale, dopo aver copiato Dixit in Applicazioni:

```bash
xattr -dr com.apple.quarantine /Applications/Dixit.app
```

Va fatto una volta sola: gli aggiornamenti successivi li installi da dentro Dixit.

## Primo avvio

1. Dixit scarica i modelli del livello adatto al tuo Mac (vedi «Livello dei modelli» più sotto): da circa 6,5 GB per il livello Base a circa 9 GB per l'Alto. Li prende da Hugging Face, con verifica dell'integrità. Parte quando premi **Inizia download** e mostra velocità e tempo che manca; con **Più tardi** Dixit si chiude e al prossimo avvio te lo richiede. Se invece il download era già partito e si interrompe, al prossimo avvio riprende da solo da dove era arrivato.
2. Poi chiede tre permessi di macOS:
   - **Microfono:** per la tua voce;
   - **Registrazione schermo e audio di sistema:** per l'audio degli altri partecipanti;
   - **Accessibilità:** per riconoscere l'inizio di una call e leggere i nomi da Teams e Meet.
3. In Teams imposta la lingua parlata su italiano.

Se un permesso è stato negato, attivalo da **Impostazioni di Sistema › Privacy e sicurezza** e torna in Dixit. Se la registrazione ancora non parte, riavvia Dixit.


## Livello dei modelli

In **Impostazioni › Trascrizione › Livello dei modelli** scegli quanto è precisa e quanto pesa la trascrizione definitiva, quella che Dixit scrive a fine riunione:

| Livello | Com'è | Modello | Consigliato per |
|---|---|---|---|
| **Base** | La più veloce e leggera, un po' meno precisa | Whisper large-v3-turbo compresso, 0,6 GB | Mac con meno di 16 GB di RAM |
| **Medio** | Veloce e precisa | Whisper large-v3-turbo, 1,6 GB | Gli altri Mac, compresi gli M1 Pro |
| **Alto** | La più precisa, lenta sui Mac meno potenti | Whisper large-v3, 3,1 GB | M2 o successivi in versione Pro, Max o Ultra, con almeno 24 GB di RAM |

Il live e il riassunto sono uguali per tutti i livelli. Accanto al livello adatto al tuo Mac c'è **Consigliato per questo Mac**. **Usa** scarica il modello se manca e lo rende quello della trascrizione definitiva dalla riunione successiva. Poi Dixit cancella il modello del livello precedente per liberare spazio; se torni a quel livello lo scarica di nuovo.

Se il livello che usi non è quello consigliato, all'avvio Dixit te lo propone una sola volta: **Passa a …** cambia livello, **Tieni …** lascia tutto com'è. Puoi cambiare idea quando vuoi dalle Impostazioni.
## Registrare una riunione

- **In automatico:** quando inizia una call su Teams, Zoom o Meet Dixit parte da solo e mostra per 20 secondi un banner con **Annulla**, che butta la registrazione: la cartella va nel Cestino. Si ferma quando la call finisce. La riunione prende il titolo della call; se Dixit non riesce a leggerlo, si chiama «Riunione» seguita dal programma (per esempio «Riunione Teams»).
- **A mano:** avvia e ferma la registrazione dalla finestra di Dixit o dal menu dell'icona. Se la avvii durante una call, Dixit la collega alla call e si ferma da solo quando finisce. Fuori da una call la nuova registrazione si chiama «Riunione».
- Mentre registri vedi la trascrizione live. I nomi dei parlanti arrivano a fine riunione.
- **Solo il tuo microfono:** se l'audio degli altri non arriva, all'inizio della registrazione Dixit ti avvisa con una notifica e continua a registrare la tua voce. Controlla il permesso **Registrazione schermo e audio di sistema** in **Impostazioni di Sistema › Privacy e sicurezza**.
- **Google Meet nel browser:** per avere i nomi dei parlanti Dixit accende i sottotitoli di Meet a inizio call. Li vedi solo tu, non gli altri. Se li spegni, Dixit non li riaccende.
- **Muto su Teams:** quando sei in muto nella call, Dixit non registra né trascrive la tua voce, e accanto al tempo di registrazione compare «Microfono in muto». Su Zoom e Meet il microfono viene registrato anche in muto.

### Pausa e menu dell'icona

L'icona di Dixit nella barra dei menu ha i comandi principali: **Avvia registrazione**, **Metti in pausa** e **Riprendi registrazione**, **Interrompi e salva**, **Annulla registrazione**, **Apri Dixit**, **Impostazioni…**, **Controlla aggiornamenti…** ed **Esci da Dixit**. In pausa Dixit non registra.

- **Annulla registrazione** butta la riunione in corso: la sua cartella va nel Cestino, da cui la puoi recuperare.
- Chiudere la finestra non chiude Dixit. Se esci (**Cmd+Q** o **Esci da Dixit**) mentre registri, Dixit prima ferma e salva, poi si chiude.
- Se l'audio non si riesce a salvare (per esempio a disco pieno) Dixit ti avvisa: controlla lo spazio libero.

## Note durante la call

Scrivi nel campo note e premi **Invio**: la nota resta agganciata al punto della trascrizione in cui l'hai scritta, anche se hai messo in pausa; compare dentro la trascrizione e aiuta il riassunto. Per correggere o eliminare una nota passaci sopra con il mouse: si può fare mentre registri e, dopo, dalla vista della riunione.

## A fine call

1. Dixit rifà la trascrizione con un modello più preciso e attribuisce le battute ai parlanti.
2. Riconosce il tipo di riunione (SAL, analisi, mix o altro) e scrive il riassunto adatto.
3. Se il tipo è sbagliato, cambialo nella vista della riunione: il riassunto si rigenera. Se il riassunto automatico non è ancora pronto, userà il tipo che hai scelto. Se avevi modificato il riassunto, Dixit chiede conferma prima di sostituirlo.

Finché il riassunto non è pronto, la barra a sinistra mostra «Riassunti in corso» con la fase di ognuno, compresa la percentuale della trascrizione definitiva. La X sulla riga ferma il riassunto. Se è automatico e non è ancora partito, lo annulla solo per quella riunione: la trascrizione e i parlanti vanno avanti, e il riassunto lo generi quando vuoi. Quando resta solo la trascrizione definitiva, la barra mostra «Trascrizione in corso».

Puoi correggere il riassunto direttamente nella riunione: le modifiche si salvano mentre scrivi.

Per dare un nome a un «Parlante X», rinominalo nel pannello dei parlanti: nelle riunioni successive Dixit prova a riconoscere quella voce, e usa il nome solo quando è abbastanza sicuro.

## Ritrovare e gestire le riunioni

- **Cerca:** il campo **Cerca nelle riunioni**, nella barra a sinistra, cerca nei titoli, nelle trascrizioni, nelle note e nei riassunti, con le parole in qualsiasi ordine. Il clic su un risultato apre la riunione vicino al punto trovato; se le parole sono solo nel titolo o nel riassunto, la apre come sempre.
- **Rinomina:** usa la matita sulla riga nella barra a sinistra, oppure clicca il titolo nella riunione. La cartella sul disco conserva il nome di prima.
- **Eliminare:** prima di eliminare note, modelli o registrazioni da recuperare, Dixit chiede conferma.

## Importa audio e Ritrascrivi

Sono funzioni beta, accese di default: le trovi in **Impostazioni › Beta**.

- **Importa audio:** premi **Importa audio** nella barra a sinistra, oppure trascina il file nella finestra. Dixit crea una nuova riunione con la sua trascrizione. Accetta file audio e video (per esempio m4a, mp3, wav, mp4).
- **Ritrascrivi:** nella riunione premi **Ritrascrivi** per rifare la trascrizione con un'altra lingua o un altro modello. Serve l'audio salvato. Se è già in corso un'altra trascrizione, si mette in coda; puoi annullarla.

## Collegare un agente

Dixit può fare da memoria ai tuoi agenti (Claude Code, Claude Desktop, Codex, Antigravity, Gemini CLI, Cursor, VS Code e altri): chiedi cosa si è detto nella call in corso, cerca nelle riunioni passate o fai trascrivere un file audio o video. Dixit deve essere aperta perché gli agenti si colleghino.

1. Apri **Impostazioni › Automazione › Agenti** e accendi **Server MCP locale**.
2. Scegli il tuo agente dal menu e copia il comando o la configurazione che compare, seguendo l'indicazione sopra (di solito: incolla nel terminale, oppure aggiungi a un file e riavvia l'agente).
3. Chiedi all'agente, ad esempio: «Cosa ha detto Mario negli ultimi 5 minuti?» o «Quando abbiamo fissato la demo?».

Il server risponde solo dal tuo Mac; quello che l'agente fa poi con il testo dipende dall'agente.

## Dove trovo i file

Ogni riunione ha una cartella in `~/Documents/Dixit/<AAAA-MM-GG HH.MM Titolo>/` con l'audio, la trascrizione in Markdown con le tue note e i file che servono a Dixit. Il riassunto resta dentro Dixit: per portarlo altrove usa **Copia**. Anche la trascrizione ha **Copia**, che riporta il nome di chi parla quando Dixit lo conosce.

In **Impostazioni › Registrazioni** l'opzione **Salva le registrazioni audio** è accesa. Se la spegni Dixit non conserva l'audio: resta la trascrizione fatta dal vivo, e non potrai riascoltare né ritrascrivere quelle riunioni.

Per eliminare più riunioni insieme selezionale nella barra laterale con **Cmd+clic** (una alla volta) o **Maiusc+clic** (un intervallo), poi premi il cestino accanto a «N selezionate»; **Esc** annulla la selezione. Alla conferma, la casella «Sposta nel Cestino anche la cartella» (attiva di default) sposta anche le cartelle nel Cestino di macOS, da cui si possono recuperare.

## Spazio su disco

L'audio è la parte che pesa: circa 30 MB per ora di riunione. Quanto occupano le tue registrazioni, e quanto di questo è audio, lo vedi in **Impostazioni › Registrazioni › Spazio su disco**.

- **Compressione automatica:** una volta al giorno, in background, Dixit comprime l'audio delle riunioni registrate con le versioni precedenti (che pesava circa tre volte tanto). Non perdi niente: riascolto e trascrizione restano uguali. Si ferma da sola se inizia una call.
- **Eliminare l'audio vecchio:** in **Impostazioni › Registrazioni › Elimina l'audio delle riunioni vecchie** scegli dopo quanti mesi (3, 6 o 12) spostare l'audio nel Cestino. Trascrizione, riassunto, note e parlanti restano; non potrai più riascoltare né ritrascrivere quelle riunioni. Di default è spento. Lo spazio si libera quando svuoti il Cestino.

## Aggiornamenti

Dixit cerca da solo gli aggiornamenti e ti avvisa; riunioni, impostazioni e modelli restano. Per installarne uno premi **Dettagli**, leggi cosa cambia e scegli **Scarica e installa**: Dixit si riavvia. Non si può installare durante una registrazione o la trascrizione definitiva: aspetta che finiscano. Puoi anche cercarlo a mano con **Controlla aggiornamenti…** dal menu dell'icona. Al primo avvio della nuova versione un pannello riassume le novità. Per rivederlo: **Info** (in fondo alla barra laterale) › **Rivedi le novità**; dallo stesso pannello si apre anche la **Guida**. Dopo un aggiornamento macOS può chiedere di nuovo i permessi; se i nomi o l'avvio automatico non funzionano più, togli e riaggiungi Dixit in **Impostazioni di Sistema › Privacy e sicurezza › Accessibilità**.
