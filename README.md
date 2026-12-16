# llm-router

Router locale tra IDE/agent e LLM che sceglie il modello in base al task.
MVP: solo Anthropic, routing tra i modelli Claude.

**Stato: Step 3, routing attivo.** Tre modalità:

- `observe` (Step 1): inoltra ogni richiesta senza modificarla e registra in
  SQLite feature della richiesta e usage della risposta;
- `shadow` (Step 2): calcola anche quale modello *avrebbe* scelto il router e
  lo registra, senza applicarlo;
- `active` (Step 3): applica la decisione, riscrive la richiesta per il
  modello scelto e ripiega su un altro modello in caso di errore.

## Struttura

```
crates/
  router-core/   libreria: proxy, feature extraction, parser usage SSE,
                 config e motore di regole, adattamento richieste, store, report
  router-cli/    binario `llm-router` (serve, report, replay, check-config, explain)
  router-app/    app desktop Tauri 2 + SolidJS (frontend qui, Rust in src-tauri/)
```

## Build

```bash
cargo build --release
cargo test
```

## Uso

```bash
# 1. avvia il proxy (solo loopback; --allow-remote per forzare)
./target/release/llm-router serve --db ~/.llm-router/log.db

# 2. in un altro terminale, punta Claude Code al proxy
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
claude

# 3. dopo qualche giorno di uso reale
./target/release/llm-router report --db ~/.llm-router/log.db --since-hours 168 \
    --pricing pricing.example.json
```

Opzioni di `serve` (anche come variabili d'ambiente):

| flag | env | default |
|---|---|---|
| `--listen` | `LLM_ROUTER_LISTEN` | `127.0.0.1:8787` |
| `--upstream` | `LLM_ROUTER_UPSTREAM` | `https://api.anthropic.com` |
| `--db` | `LLM_ROUTER_DB` | `llm-router.db` |
| `--log-prompts` | `LLM_ROUTER_LOG_PROMPTS` | off |
| `--mode` | `LLM_ROUTER_MODE` | `observe` (oppure `shadow`, `active`) |
| `--config` | `LLM_ROUTER_CONFIG` | nessuno (obbligatorio con `shadow`) |

Log più dettagliati: `RUST_LOG=router_core=debug`.

Ogni richiesta produce una riga di log, ad esempio:

```
POST /v1/messages 200 model=claude-opus-5-5 shadow=claude-haiku-5-5 [domande-semplici] in=12 out=310 cache_rd=41000 ...
```

`shadow==` significa che il router avrebbe scelto lo stesso modello.

## Step 2: routing in ombra

```bash
cp router.example.yaml router.yaml          # poi adattalo, prezzi inclusi
./target/release/llm-router check-config --config router.yaml
./target/release/llm-router serve --mode shadow --config router.yaml --db ~/.llm-router/log.db

# dopo qualche giorno
./target/release/llm-router report --db ~/.llm-router/log.db --config router.yaml
```

Il database dello Step 1 viene migrato automaticamente (nuove colonne
`shadow_*`); le righe già registrate restano.

### Configurazione (`router.yaml`)

- **`models`**: catalogo dei modelli che il router può scegliere, con `rank`
  (1 = il più piccolo), context window, output massimo, `price` in USD per
  milione di token e le capacità usate in modalità attiva:
  - `thinking_modes`: valori di `thinking.type` accettati; una richiesta con un
    valore diverso viene adattata;
  - `forced_tool_choice`: se `false`, le richieste con `tool_choice` di tipo
    `any`/`tool` non vengono mai mandate a quel modello;
  - `sampling_params`: se `false`, `temperature`/`top_p`/`top_k` vengono tolti;
  - `fallback_to`: modelli da provare, in ordine, su 429, 5xx e 529.
- **`families`**: rank per modelli richiesti che non sono nel catalogo (versioni
  precedenti, id con data), per prefisso.
- **`tiers`**: un tier è un modello più un eventuale `effort` (`low`,
  `medium`, `high`, `xhigh`, `max`, inviato come `output_config.effort`). Senza
  `effort` resta quello del client o il default del modello. Il vecchio
  `thinking_budget` non è più accettato: i modelli 5.x rifiutano
  `budget_tokens`.
- **`profiles`**: ciascuno ha regole, tier di default e:
  - `client_model_policy`: `honor` (tiene il modello del client),
    `override` (decidono le regole), `downgrade_only` (decidono le regole, ma
    mai sopra il modello chiesto dal client). Default: `downgrade_only`.
  - `sticky`: un solo modello per conversazione, per non perdere il prompt cache.
  - `allow_escalation`: con sticky attivo, una regola esplicita su un turno
    successivo può spostare la sessione verso l'alto, mai verso il basso. Il
    tier di default non fa mai salire una sessione.
- **`default_profile`**: profilo usato quando il client chiede un modello
  concreto. Per scegliere un profilo esplicitamente, il client chiede il
  modello `router/<profilo>` (solo in modalità attiva: in modalità ombra
  queste richieste vengono rifiutate con un 400, perché Anthropic non conosce
  quei nomi).

Condizioni disponibili in `when` (tutte quelle presenti devono valere):
`context_tokens`, `max_tokens`, `message_count`, `user_turns`, `tool_count`
(range con `min`/`max`), `tools`, `thinking`, `images`, `in_tool_loop`
(booleani), `requested_model`, `last_user_message`, `system_prompt` (regex,
senza distinzione tra maiuscole e minuscole). Un campo sconosciuto è un errore,
così un refuso non disattiva una regola in silenzio.

`last_user_message` è l'ultimo testo scritto dall'utente: vengono ignorati i
risultati dei tool (in un ciclo agentico l'ultimo messaggio è quasi sempre un
tool result) e i blocchi `<system-reminder>` che Claude Code inserisce nei
messaggi.

Ordine di valutazione: profilo → policy sul modello del client → regole (vince
la prima) → vincoli (context window, tool forzati) → tetto di
`downgrade_only` → sessione.

Il router sceglie il modello **solo all'inizio di una conversazione**. I turni
successivi restano sullo stesso modello (salvo escalation). Una conversazione
già in corso che il router non conosce, per esempio iniziata prima di
attivarlo, resta sul modello chiesto dal client (regola
`conversation_in_progress`). In modalità attiva, dopo un riavvio il router
recupera dal database il modello di ogni conversazione recente.

### Provare le regole

```bash
./target/release/llm-router explain --config router.yaml richiesta.json
```

Stampa la decisione, il motivo e le feature estratte per un body
`/v1/messages` salvato in un file.

### Rigiocare una configurazione sui log (`replay`)

```bash
./target/release/llm-router replay --db ~/.llm-router/log.db --config router.yaml \
    --pricing pricing.example.json --since-hours 168
```

Riapplica una configurazione, anche modificata, a tutte le richieste
`/v1/messages` registrate, in ordine di tempo e con un motore nuovo: le
sessioni sticky e il loro TTL si comportano come se il router fosse stato
attivo con quella configurazione. Il report mostra:

- quante richieste sarebbero andate su un modello diverso da quello che le ha
  servite davvero, e quante decisioni cambiano rispetto a quelle registrate al
  momento (in ombra o attive);
- il costo stimato con la nuova configurazione, calcolato come per la modalità
  ombra (cambi di modello dentro una sessione inclusi);
- la ripartizione per regola e alcuni esempi di decisioni cambiate
  (`--examples N`, `--json` per l'output completo).

**Limite importante:** il database non salva il system prompt, e salva
l'ultimo messaggio dell'utente solo se il proxy gira con `--log-prompts`. Senza
quel testo le regole `last_user_message` non possono scattare, e il replay
ricade sulle altre regole o sul tier di default. Il report dice quante
richieste sono interessate. Se vuoi usare `replay` per tarare le regole a
parole chiave, fai girare il proxy con `--log-prompts`, tenendo presente che i
prompt finiscono nel database locale.

### Come viene stimato il costo "ombra"

Nel report, la sezione `shadow routing` confronta il costo reale con quello che
si avrebbe avuto seguendo il router:

- usa i token reali della risposta, prezzati con le tariffe del modello ombra
  (si assume una lunghezza di output simile);
- quando il modello ombra **cambia all'interno di una sessione**, le letture
  dal cache di quella richiesta vengono contate come scritture, perché il nuovo
  modello dovrebbe ricostruire il cache;
- il confronto include solo le richieste per cui sono noti i prezzi di
  entrambi i modelli.

È una stima, non una misura: il costo vero di un modello diverso dipende anche
da quanto produce e da quante iterazioni servono.

## Step 3: routing attivo

```bash
./target/release/llm-router check-config --config router.yaml
./target/release/llm-router serve --mode active --config router.yaml --db ~/.llm-router/log.db
```

Claude Code continua a chiedere i suoi modelli e il router decide in base al
`default_profile`. In alternativa scegli un profilo dal selettore `/model`: in
modalità attiva i profili compaiono in `/v1/models` come `router/<profilo>`.

Per tornare indietro basta riavviare con `--mode shadow` o `--mode observe`,
oppure togliere `ANTHROPIC_BASE_URL`.

Per applicare modifiche a `router.yaml` senza riavviare, manda `SIGHUP` al
processo (`kill -HUP <pid>`): le conversazioni in corso restano sul loro
modello, e una configurazione non valida viene segnalata nel log lasciando
attiva quella precedente.

### Cosa viene modificato nella richiesta

Solo quando il modello scelto è diverso da quello chiesto, o il tier imposta un
effort. Altrimenti i byte passano invariati. Le modifiche:

- `model`;
- `max_tokens` ridotto all'output massimo del modello, se lo supera;
- `thinking`: un tipo che il modello rifiuta viene convertito (`disabled` ↔
  `between_tools` se disponibile, altrimenti tolto: vale il default del
  modello, cioè il thinking adattivo);
- `temperature`, `top_p`, `top_k` tolti se il modello non li accetta;
- `output_config.effort` impostato dal tier; abbassato a `high` se il thinking
  è `disabled`/`between_tools`, che non funzionano a `xhigh`/`max`.

Tutti gli altri campi, anche quelli sconosciuti, restano invariati e nello
stesso ordine. Ogni modifica è registrata nella colonna `adaptations`.

### Rete di sicurezza

- **400 su una richiesta riscritta:** il router la rimanda così come l'ha
  inviata il client. Copre i casi che il catalogo non prevede, per esempio un
  header beta non supportato dal modello scelto.
- **429, 500, 502, 503, 504, 529:** il router prova i modelli in
  `fallback_to`, in ordine.
- Al massimo 3 tentativi per richiesta, e solo prima che il client abbia
  ricevuto qualcosa. Un errore che arriva dentro uno stream già iniziato
  (per esempio `overloaded_error` a metà risposta) non può essere ritentato.
- Gli header `x-llm-router-model` e `x-llm-router-request-id` nella risposta
  dicono quale modello ha risposto e quale riga del database corrisponde.

### Report

La sezione `active routing` mostra quante richieste sono andate su un altro
modello, retry e fallback, le modifiche fatte alle richieste e il confronto tra
il costo reale e quello stimato se ogni richiesta fosse andata al modello
chiesto dal client (stessi token, prezzi del modello chiesto; le richieste
`router/*` non hanno un modello di confronto e sono escluse).

## App desktop (in sviluppo)

Come l'app desktop di Ollama: vive nella barra dei menu, fa girare il proxy al
suo interno e (dallo Slice 2) lancia Claude Code già collegato al proxy.
Chiudere la finestra lascia app e proxy attivi; "Quit llm-router" ferma
entrambi.

Requisiti: Rust, Node.js 20+ e, su macOS, gli strumenti da riga di comando di
Xcode.

```bash
cd crates/router-app
npm install
npm run tauri dev      # sviluppo, con ricarica del frontend
npm run tauri build    # pacchetto .app / .dmg
```

Al primo avvio l'app crea `~/.llm-router/router.yaml` dall'esempio, se non
esiste, e usa `~/.llm-router/log.db` come database (modificabili nelle
impostazioni). Le impostazioni dell'app stanno in `settings.json` nella
cartella di configurazione dell'app. Se sulla porta c'è già un `llm-router
serve`, l'app lo mostra come "External" e lo usa senza avviarne un secondo.

La schermata **Status** mostra le richieste in tempo reale: modello chiesto e
modello servito, regola applicata, token, latenza, fallback ed errori, e il
costo stimato confrontato con quello sul modello chiesto. In modalità ombra
indica quale modello il router *avrebbe* scelto. I prezzi vengono da
`router.yaml`, completati con `pricing.example.json` per i modelli fuori
catalogo.

Quando `router.yaml` cambia su disco, l'app lo ricarica entro un paio di
secondi senza riavviare il proxy. Le conversazioni in corso restano sul loro
modello, e una configurazione non valida viene segnalata lasciando attiva
quella precedente. C'è anche il pulsante "Reload config".

**Costi.** La pagina Costs mostra, per 24 ore, 7 giorni, 30 giorni o tutto il
log: costo totale, risparmio rispetto ai modelli chiesti dal client, richieste
dirottate ed errori, percentuale di cache; un grafico nel tempo (orario fino a
due giorni, poi giornaliero) del costo reale contro quello sui modelli chiesti,
con vista a tabella; la ripartizione per modello, per regola e per percorso
"chiesto → servito". In modalità ombra stima anche quanto sarebbero costate le
scelte del router, senza la penalità della ricostruzione del cache (per quella
c'è `llm-router replay`). Le richieste di modelli senza prezzo vengono
elencate e non entrano nei costi.

**Regole.** La pagina Rules ha due viste sullo stesso file, Form e YAML, e si
passa dall'una all'altra in qualunque momento.

La vista **Form** copre profili, regole e tier: profilo di default e memoria
delle sessioni; per ogni profilo politica sul modello del client, sticky,
escalation, tier di default e regole (nome, tier, condizioni, ordine con le
frecce, aggiunta e rimozione); per i tier modello ed effort. Rinominare un tier
aggiorna tutte le regole e i profili che lo usano; rinominare il profilo di
default aggiorna `default_profile`. Il form modifica il documento YAML, non lo
riscrive: cambiano solo le righe toccate, e commenti, allineamenti e ordine
delle chiavi restano come li hai scritti.

Nel Form, la sezione **Models & prices** copre il catalogo dei modelli: rank,
context window, output massimo, cosa accetta ciascun modello (thinking e
relative modalità, `tool_choice` forzato, parametri di campionamento), la
catena di fallback e i prezzi, compresa la fascia per i prompt lunghi. Ogni
modello mostra da dove arriva il suo prezzo: da `router.yaml`, dal listino
incluso nell'app (con un pulsante per copiarlo nel file) o da nessuna parte, e
allora i costi non vengono stimati. Rinominare un modello aggiorna i tier e le
catene di fallback che lo usano. In fondo, le famiglie: il rank da dare ai
modelli richiesti che non sono nel catalogo.

La vista **YAML** apre `router.yaml` in un editor (CodeMirror)
con numeri di riga ed evidenziazione:

- la configurazione viene validata mentre scrivi, con lo stesso codice Rust che
  usa il proxy; un errore viene segnato sulla riga che lo causa;
- avvisi per configurazioni valide ma sospette: modelli senza prezzo, o una
  regola senza condizioni che rende irraggiungibili quelle dopo;
- quando il testo è valido, un'anteprima rigioca le richieste registrate (24
  ore, 7 giorni, 30 giorni o tutto) e confronta la configurazione nell'editor
  con quella su disco e con ciò che è successo davvero: decisioni cambiate,
  costo stimato nei tre casi, ripartizione per regola, esempi di richieste che
  cambierebbero;
- "Save and apply" salva (tenendo una copia in `router.yaml.bak`) e applica la
  configurazione senza riavviare il proxy. Se il file cambia su disco mentre
  hai modifiche non salvate, l'app te lo segnala invece di sovrascrivere in
  silenzio.

Come per `replay`, le regole `last_user_message` si possono rigiocare solo
sulle richieste registrate con "Log prompt text" attivo.

**Impostazioni avanzate.** In Settings, sotto "Advanced": quanti tentativi fare
per richiesta in modalità active (primo tentativo, fallback e ritentativo con il
modello originale; 1 li disattiva) e la dimensione massima di una richiesta, in
MiB (64 di default). Salvando, il proxy, se è attivo, riparte con i nuovi
valori.

**Launcher.** Dalla schermata Status o dal menu della barra ("Launch Claude
Code", con le ultime cartelle usate) l'app apre Claude Code nella cartella
scelta, nel terminale impostato (Ghostty, Terminal o iTerm2), con
`ANTHROPIC_BASE_URL` impostato solo per quella sessione. In modalità attiva puoi
scegliere un profilo: Claude Code viene avviato con `--model router/<profilo>`.

- Ghostty: serve la versione 1.3 o successiva (AppleScript). Al primo avvio
  macOS chiede il permesso di Automazione per controllare Ghostty. Se Ghostty è
  più vecchio o il permesso viene negato, l'app ripiega su
  `open -na Ghostty --args -e …`.
- Prima di aprire il terminale, l'app controlla i `settings.json` di Claude
  Code (utente, progetto, locale e managed): se uno imposta un altro
  `ANTHROPIC_BASE_URL` nel blocco `env`, quel valore avrebbe la precedenza e la
  sessione salterebbe il proxy, quindi l'app lo segnala invece di aprire.
- Il launcher funziona solo su macOS per ora.

Dopo aver cambiato un comando o un tipo esposto al frontend, rigenera i tipi
TypeScript con `npm run bindings`.

Stato:

| Slice | Contenuto | Stato |
|---|---|---|
| 0 | Barra dei menu, proxy in-process con start/stop, rilevamento porta occupata, impostazioni | ✅ |
| 1 | Eventi live dal core, configurazione ricaricabile, schermata Stato | ✅ |
| 2 | Launcher di Claude Code in Ghostty (o altro terminale) con profilo | ✅ |
| 3 | Dashboard dei costi | ✅ |
| 4 | Editor YAML delle regole con validazione e anteprima `replay` | ✅ |
| 5 | Editor a form, sullo stesso documento YAML | ✅ |
| 6 | Modelli e prezzi, impostazioni avanzate | ✅ |
| 7 | Avvio al login, avviso all'uscita, pacchetto firmato | |

L'app desktop di Claude non usa `ANTHROPIC_BASE_URL`: legge il gateway dalla
sua configurazione di inferenza di terze parti (Developer Mode). Non si può
quindi "lanciare con il proxy" come Claude Code; una configurazione guidata
arriverà più avanti.

## Cosa fa (e cosa non fa)

- **Pass-through byte per byte.** Il body arriva ad Anthropic identico a come
  lo manda il client: nessuna ri-serializzazione, quindi campi nuovi o
  sconosciuti e feature beta non vengono persi. Gli header vengono inoltrati
  tutti, tranne quelli hop-by-hop e `accept-encoding` (lo togliamo per
  ricevere lo stream non compresso e poterlo leggere).
- **Tee dello stream.** La risposta SSE passa al client chunk per chunk; una
  copia alimenta il parser che estrae `usage` (input, output, cache write/read),
  modello effettivo, stop reason ed errori.
- **Tutti gli endpoint vengono inoltrati**: `/v1/messages`,
  `/v1/messages/count_tokens`, `/v1/models` e qualsiasi altro path.
- **Disconnessioni**: se il client chiude a metà stream, il record viene
  salvato con `completed = 0` e l'usage visto fino a quel momento.
- **Upstream irraggiungibile**: risposta 502 in formato errore Anthropic.
- `GET /_router/health` per controllare che il proxy sia attivo.

## Privacy

- Le credenziali **non** vengono mai salvate: si registra solo il tipo
  (`x-api-key`, `bearer`, `none`). C'è un test che lo verifica sul file del DB.
- Il testo dei prompt **non** viene salvato, salvo `--log-prompts`, e anche in
  quel caso solo l'ultimo messaggio utente.
- System prompt, sessione e `metadata.user_id` sono salvati solo come hash.

## Le domande dello Step 1 e dove trovare la risposta

| Domanda | Sezione del report |
|---|---|
| API key o token di abbonamento? | `auth kind` |
| Quali endpoint e quali beta usa il client? | `endpoints`, `anthropic-beta values` |
| Quante richieste vanno già su un modello piccolo? | `/v1/messages by model` |
| Dove si concentra la spesa, quanto incide il cache? | colonne `cache_rd`, `hit%`, `cost$` |
| L'hash di sessione distingue le conversazioni? | `sessions` (numero, durata, richieste per sessione) |

### Verifiche manuali da fare

1. **Modalità auto di Claude Code**: verifica che funzioni attraverso il proxy.
2. **Thinking tra modelli**: risolta dalla documentazione. Quando una
   richiesta contiene blocchi di thinking che il modello di destinazione non sa
   leggere, l'API li scarta senza errore e senza fatturarli. Cambiare modello a
   metà conversazione non fallisce, ma perde il ragionamento precedente e il
   cache: per questo il router sceglie solo all'inizio della conversazione.

## Query utili

```sql
-- richieste più grandi (candidati a "contesto enorme")
SELECT requested_model, est_input_tokens, input_tokens + cache_read_tokens AS real_in
FROM requests WHERE path = '/v1/messages' ORDER BY real_in DESC LIMIT 20;

-- stima vs conteggio reale (per tarare l'euristica caratteri/token)
SELECT AVG(1.0 * est_input_tokens /
           NULLIF(input_tokens + cache_read_tokens + cache_creation_tokens, 0))
FROM requests WHERE path = '/v1/messages';

-- distribuzione max_tokens / tool per modello richiesto
SELECT requested_model, max_tokens, tool_count, COUNT(*)
FROM requests WHERE path = '/v1/messages'
GROUP BY 1, 2, 3 ORDER BY 4 DESC;
```

## Prezzi

I prezzi sono già compilati con i valori ufficiali di Anthropic al 15/12/2026
([pagina prezzi](https://platform.claude.com/docs/en/about-claude/pricing)), in
USD per milione di token:

- in `router.yaml` (`models.*.price`) per i modelli del catalogo;
- in `pricing.example.json` anche per modelli più vecchi che il client può
  ancora chiedere (Opus 5, Sonnet 5, Haiku 4.5). Le chiavi sono prefissi del
  nome modello; vince il più lungo. I prezzi del file `--pricing` hanno la
  precedenza su quelli di `router.yaml`.

Per avere il costo di tutto il traffico reale passa entrambi:
`report --config router.yaml --pricing pricing.example.json`.

Note sul calcolo:

- **Haiku 5.5 ha due fasce**: se il prompt (input + letture e scritture del
  cache) supera i 100k token, la richiesta paga il prezzo più alto
  (`long_context`). Per questo i costi sono calcolati richiesta per richiesta.
- `cache_write` è la tariffa del cache a 5 minuti. Se il client usa il cache
  a 1 ora (2× l'input invece di 1,25×), il costo delle scritture risulta
  sottostimato: la risposta di Anthropic distingue le due durate, ma il proxy
  per ora non legge quel dettaglio.
- Non sono gestiti fast mode, Batch API e il moltiplicatore 1,1× per
  l'inferenza solo USA.

## Prossimo step

Slice 7 dell'app desktop: avvio al login, avviso all'uscita con il proxy
attivo, pacchetto firmato.
