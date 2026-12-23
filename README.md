# KrinoLM

*The right model for every task.*

A local router between your IDE/agents and the LLM that picks the model based on the task.
It routes among Claude models, served by Anthropic and, optionally, by Amazon
Bedrock as a second provider.

**Status: Step 3, active routing.** Three modes:

- `observe` (Step 1): forwards every request unchanged and records request
  features and response usage in SQLite;
- `shadow` (Step 2): also works out which model the router *would* have chosen
  and records it, without applying it;
- `active` (Step 3): applies the decision, rewrites the request for the chosen
  model and falls back to another model on errors.

## Layout

```
crates/
  krinolm-core/   library: proxy, feature extraction, SSE usage parser,
                 config and rule engine, request adaptation, store, report
  krinolm-cli/    `krino` binary (serve, report, replay, check-config, explain)
  krinolm-app/    Tauri 2 + SolidJS desktop app (frontend here, Rust in src-tauri/)
```

## Build

```bash
cargo build --release
cargo test
```

## Usage

```bash
# 1. start the proxy (loopback only; --allow-remote to override)
./target/release/krino serve --db ~/.krinolm/log.db

# 2. in another terminal, point Claude Code at the proxy
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
claude

# 3. after a few days of real use
./target/release/krino report --db ~/.krinolm/log.db --since-hours 168 \
    --pricing pricing.example.json
```

`serve` options (also available as environment variables):

| flag | env | default |
|---|---|---|
| `--listen` | `KRINOLM_LISTEN` | `127.0.0.1:8787` |
| `--upstream` | `KRINOLM_UPSTREAM` | `https://api.anthropic.com` |
| `--db` | `KRINOLM_DB` | `krinolm.db` |
| `--log-prompts` | `KRINOLM_LOG_PROMPTS` | off |
| `--mode` | `KRINOLM_MODE` | `observe` (or `shadow`, `active`) |
| `--config` | `KRINOLM_CONFIG` | none (required with `shadow`) |

More detailed logs: `RUST_LOG=krinolm_core=debug`.

Each request produces one log line, for example:

```
POST /v1/messages 200 model=claude-opus-5-5 shadow=claude-haiku-5-5 [domande-semplici] in=12 out=310 cache_rd=41000 ...
```

`shadow==` means the router would have chosen the same model.

## Step 2: shadow routing

```bash
cp router.example.yaml router.yaml          # then adapt it, prices included
./target/release/krino check-config --config router.yaml
./target/release/krino serve --mode shadow --config router.yaml --db ~/.krinolm/log.db

# a few days later
./target/release/krino report --db ~/.krinolm/log.db --config router.yaml
```

A Step 1 database is migrated automatically (new `shadow_*` columns); rows
already recorded are kept.

### Configuration (`router.yaml`)

- **`models`**: the catalog of models the router can choose from, with `rank`
  (1 = the smallest), context window, maximum output, `price` in USD per
  million tokens, and the capabilities used in active mode:
  - `thinking_modes`: accepted `thinking.type` values; a request with a
    different value is adapted;
  - `forced_tool_choice`: if `false`, requests whose `tool_choice` is `any`/`tool`
    are never sent to that model;
  - `sampling_params`: if `false`, `temperature`/`top_p`/`top_k` are removed;
  - `fallback_to`: models to try, in order, on 429, 5xx and 529.
- **`families`**: rank for requested models that are not in the catalog (older
  versions, dated ids), by prefix.
- **`tiers`**: a tier is a model plus an optional `effort` (`low`, `medium`,
  `high`, `xhigh`, `max`, sent as `output_config.effort`). Without `effort`, the
  client's value or the model default is kept. The old `thinking_budget` is no
  longer accepted: 5.x models reject `budget_tokens`.
- **`profiles`**: each has rules, a default tier and:
  - `client_model_policy`: `honor` (keep the client's model), `override` (the
    rules decide), `downgrade_only` (the rules decide, but never above the model
    the client asked for). Default: `downgrade_only`.
  - `sticky`: one model per conversation, so the prompt cache is not lost.
  - `allow_escalation`: with sticky on, an explicit rule on a later turn can move
    the session up, never down. The default tier never moves a session up.
- **`default_profile`**: the profile used when the client asks for a concrete
  model. To pick a profile explicitly, the client asks for the model
  `router/<profile>` (active mode only: in shadow mode these requests are
  rejected with a 400, because Anthropic does not know those names).

Conditions available in `when` (all those present must hold):
`context_tokens`, `max_tokens`, `message_count`, `user_turns`, `tool_count`
(ranges with `min`/`max`), `tools`, `thinking`, `images`, `in_tool_loop`
(booleans), `requested_model`, `last_user_message`, `system_prompt` (regexes,
case-insensitive). An unknown field is an error, so a typo does not silently
disable a rule.

`last_user_message` is the last text typed by the user: tool results are
ignored (in an agentic loop the last message is almost always a tool result),
and so are the `<system-reminder>` blocks Claude Code inserts into messages.

Evaluation order: profile → client model policy → rules (first match wins) →
constraints (context window, forced tools) → `downgrade_only` cap → session.

The router chooses the model **only at the start of a conversation**. Later
turns stay on the same model (unless escalated). A conversation already in
progress that the router does not know, for example one started before the
router was turned on, stays on the model the client asked for (rule
`conversation_in_progress`). In active mode, after a restart the router
recovers the model of each recent conversation from the database.

### Budgets

`budgets` sets limits on what requests cost (USD, from the prices in the
config) or on how many there are, per calendar `day`, `week` (Monday to
Sunday) or `month`, in local time:

```yaml
budgets:
  - name: opus-giornaliero
    scope: { model: claude-opus-5-5 }   # optional: model served, profile, tier
    window: day
    limit: 20                           # USD (metric: cost_usd, the default)
    warn_at: [0.5, 0.8]                 # notify at 50% and 80% (default 0.8)
    mode: enforce                       # soft (default): notify only
    on_exceed: downgrade                # or: block
    downgrade_to: medium
  - name: tetto-mensile
    window: month
    metric: requests                    # count requests instead of cost
    limit: 3000
```

- Every budget notifies when a `warn_at` threshold is passed and when the limit
  is reached, once per window: a warning line in `krino serve`'s log, a system
  notification in the app.
- `mode: enforce` also acts, in active mode only:
  - `on_exceed: downgrade`: **new** conversations in scope go to
    `downgrade_to`; conversations already running keep their model, because
    switching would rebuild the prompt cache. An escalation that would land on
    a model whose budget is used up does not happen. A "downgrade" never moves
    a request to a bigger model or to one whose context window is too small.
  - `on_exceed: block`: every request in scope is refused with a 400
    `invalid_request_error` that names the budget, so Claude Code shows it
    instead of retrying. Blocked requests are logged and do not count.
- Counters are rebuilt from the log when the proxy starts and when the config
  is reloaded, then updated with each request. A cost is known only when the
  response ends, so the request that crosses a limit, and those already in
  flight, still complete.
- Budgets count the traffic that goes through this KrinoLM. They are a way to
  keep an eye on spending and steer it, not a security control: a session
  without `ANTHROPIC_BASE_URL` bypasses them, and costs are estimates (see
  [Prices](#prices)). For hard limits use the provider's own spend limits.
- `replay` does not simulate budgets.

### Amazon Bedrock as a second provider

KrinoLM can send some requests to **Claude in Amazon Bedrock** (the
`bedrock-mantle` endpoint) instead of Anthropic. That endpoint takes the same
Messages API body and streams the same SSE events, at
`https://bedrock-mantle.<region>.api.aws/anthropic/v1/messages`, with model ids
prefixed by `anthropic.` (for example `anthropic.claude-opus-5-5`).

A Bedrock model is a catalog entry with a `provider`:

```yaml
providers:
  bedrock:
    kind: bedrock_mantle
    region: eu-central-1
    auth: aws_profile        # default; or bearer_env
    profile: default         # optional AWS CLI profile

models:
  claude-opus-5-5@bedrock:
    provider: bedrock
    upstream_model: anthropic.claude-opus-5-5
    rank: 3
    context_window: 1000000
    max_output: 128000
    thinking_modes: [adaptive]
    forced_tool_choice: false
    sampling_params: false
    price: { input: 4.00, output: 20.00, cache_write: 5.00, cache_read: 0.20 }
  claude-opus-5-5:
    # ...
    fallback_to: [claude-opus-5-5@bedrock]   # Anthropic overloaded -> same model on Bedrock
```

It then works like any other model: in tiers, as a `fallback_to` target, in
budget scopes. The log, prices, budgets and the Costs page use the catalog name
(`claude-opus-5-5@bedrock`), and the `provider` column records where each
request went (`via=bedrock` in the log line). Requests go to a provider only in
active mode.

- **Credentials are never stored.** With `auth: aws_profile` (the default)
  KrinoLM runs your AWS CLI v2 (`aws configure export-credentials`), so SSO,
  assumed roles and static keys work as they do in a terminal, keeps the
  credentials in memory until they expire and signs each request with SigV4. If
  an SSO session has expired, the error tells you to run `aws sso login`. With
  `auth: bearer_env`, KrinoLM reads an Amazon Bedrock API key from the
  environment variable named in `bearer_env`. This is handier for `krino serve`
  than for the app, which does not see your shell's variables.
- **The client's Anthropic credentials are never sent to Bedrock**, and Bedrock
  credentials never reach Anthropic.
- `anthropic-beta` is forwarded by default. If Bedrock rejects a beta that
  Claude Code sends, set `anthropic_beta: drop`. In any case, a 400 on a
  rewritten request is retried as the client sent it, at Anthropic (see
  [Safety net](#safety-net)).
- `count_tokens` stays with Anthropic even when the decision points to a
  Bedrock model: Bedrock may not serve it, and the count is the same. Anthropic
  also remains the default upstream, so Claude Code still needs its usual
  credentials.
- Prices: on the global endpoint Bedrock's Claude prices equal Anthropic's;
  regional endpoints cost 10% more. Set the price of each Bedrock model
  accordingly.
- Not available on `bedrock-mantle`: the Models endpoint, server-side tools
  (web search, code execution, web fetch), the Files API and URL sources,
  batches.

### Trying out rules

```bash
./target/release/krino explain --config router.yaml request.json
```

Prints the decision, the reason and the extracted features for a
`/v1/messages` body saved in a file.

### Replaying a configuration on the logs (`replay`)

```bash
./target/release/krino replay --db ~/.krinolm/log.db --config router.yaml \
    --pricing pricing.example.json --since-hours 168
```

Re-applies a configuration, edited or not, to every recorded `/v1/messages`
request, in time order and with a fresh engine: sticky sessions and their TTL
behave as if the router had been active with that configuration. The report
shows:

- how many requests would have gone to a different model from the one that
  actually served them, and how many decisions change compared with those
  recorded at the time (shadow or active);
- the estimated cost with the new configuration, computed as in shadow mode
  (model switches within a session included);
- the breakdown by rule and some examples of changed decisions
  (`--examples N`, `--json` for the full output).

**Important limitation:** the database does not store the system prompt, and
stores the user's last message only if the proxy runs with `--log-prompts`.
Without that text, `last_user_message` rules cannot match, and the replay falls
back on the other rules or the default tier. The report says how many requests
are affected. If you want to use `replay` to tune keyword rules, run the proxy
with `--log-prompts`, bearing in mind that prompts end up in the local
database.

### How the "shadow" cost is estimated

In the report, the `shadow routing` section compares the real cost with what
following the router would have cost:

- it uses the response's real tokens, priced at the shadow model's rates
  (assuming a similar output length);
- when the shadow model **changes within a session**, that request's cache
  reads are counted as writes, because the new model would have to rebuild the
  cache;
- the comparison only includes requests for which the prices of both models are
  known.

It is an estimate, not a measurement: the real cost of a different model also
depends on how much it produces and how many iterations it needs.

## Step 3: active routing

```bash
./target/release/krino check-config --config router.yaml
./target/release/krino serve --mode active --config router.yaml --db ~/.krinolm/log.db
```

Claude Code keeps asking for its own models and the router decides based on
`default_profile`. Alternatively, pick a profile from the `/model` selector: in
active mode the profiles appear in `/v1/models` as `router/<profile>`.

To go back, restart with `--mode shadow` or `--mode observe`, or unset
`ANTHROPIC_BASE_URL`.

To apply changes to `router.yaml` without restarting, send `SIGHUP` to the
process (`kill -HUP <pid>`): conversations in progress stay on their model,
and an invalid configuration is reported in the log while the previous one
stays active.

### What changes in the request

Only when the chosen model differs from the one requested, or the tier sets an
effort. Otherwise the bytes pass through unchanged. The changes:

- `model`;
- `max_tokens` lowered to the model's maximum output, if it exceeds it;
- `thinking`: a type the model rejects is converted (`disabled` ↔
  `between_tools` if available, otherwise removed: the model default applies,
  i.e. adaptive thinking);
- `temperature`, `top_p`, `top_k` removed if the model does not accept them;
- `output_config.effort` set by the tier; lowered to `high` if thinking is
  `disabled`/`between_tools`, which do not work at `xhigh`/`max`.

All other fields, unknown ones included, stay unchanged and in the same order.
Every change is recorded in the `adaptations` column.

### Safety net

- **400 on a rewritten request:** the router resends it exactly as the client
  sent it. This covers cases the catalog does not anticipate, for example a beta
  header the chosen model does not support.
- **429, 500, 502, 503, 504, 529:** the router tries the models in
  `fallback_to`, in order.
- At most 3 attempts per request, and only before the client has received
  anything. An error that arrives inside a stream that has already started
  (for example `overloaded_error` mid-response) cannot be retried.
- The `x-krinolm-model` and `x-krinolm-request-id` response headers tell you
  which model answered and which database row matches.

### Report

The `active routing` section shows how many requests went to a different model,
retries and fallbacks, the changes made to requests, and the real cost compared
with the estimated cost if every request had gone to the model the client asked
for (same tokens, requested model's prices; `router/*` requests have no model
to compare against and are excluded).

## Desktop app

Like Ollama's desktop app: it lives in the menu bar, runs the proxy in-process
and (since Slice 2) launches Claude Code already connected to the proxy.
Closing the window leaves the app and the proxy running; "Quit KrinoLM" stops
both. Clicking the Dock icon brings the window back.

A sidebar holds the pages (Status, Costs, Rules, with Settings at the bottom)
and, always visible, the proxy: a small railway-switch mark shows whether
requests are diverted (active), only traced (shadow) or left on the main line
(observe), with the address and a Start/Stop button. A dot on Status flags a
budget near or over its limit. In a narrow window the sidebar shows icons only.
Settings are grouped (Routing, Proxy, Files, Claude Code, App, Rules in Git);
changes collect in a bar at the bottom, with Revert and Save changes.
Appearance (System, Light, Dark) and "Open at login" apply immediately; with
System the app follows macOS light or dark mode.

**Start at login and quitting.** In Settings, "Open KrinoLM at login" adds a
login item (a LaunchAgent in `~/Library/LaunchAgents`) that starts the app in
the menu bar, window hidden; it takes effect immediately and registers the copy
of the app that is running, so install it in Applications first. Quitting
(menu bar, Cmd+Q or the app menu) asks for confirmation when the proxy is
running in the app and handled requests in the last 30 minutes, because Claude
Code sessions started through it fail until KrinoLM is open again. The question
can be turned off in Settings.

Requirements: Rust, Node.js 20+ and, on macOS, the Xcode command line tools.

```bash
cd crates/krinolm-app
npm install
npm run tauri dev      # development, with frontend hot reload
npm run tauri build    # .app / .dmg package
```

On first start the app creates `~/.krinolm/router.yaml` from the example if it
does not exist, and uses `~/.krinolm/log.db` as its database (both can be
changed in the settings). The app's settings live in `settings.json` in the
app's config folder. If a `krino serve` is already running on the port, the
app shows it as "External" and uses it instead of starting a second one.

The **Status** screen shows requests in real time: requested and served model,
rule applied, tokens, latency, fallbacks and errors, and the estimated cost
compared with the cost on the requested model. In shadow mode it shows which
model the router *would* have chosen. Prices come from `router.yaml`, completed
with `pricing.example.json` for models outside the catalog.

When `router.yaml` changes on disk, the app reloads it within a couple of
seconds without restarting the proxy. Conversations in progress stay on their
model, and an invalid configuration is reported while the previous one stays
active. There is also a "Reload config" button.

**Costs.** The Costs page shows, for 24 hours, 7 days, 30 days or the whole
log: total cost, savings compared with the models requested by the client,
rerouted requests and errors, cache percentage; a chart over time (hourly up to
two days, then daily) of the real cost against the cost on the requested
models, with a table view; and the breakdown by model, by rule and by
"requested → served" route. In shadow mode it also estimates what the router's
choices would have cost, without the cache-rebuild penalty (for that there is
`krino replay`). Requests for models without a price are listed and left out
of the costs.

**Rules.** The Rules page has two views of the same file, Form and YAML, and you
can switch between them at any time.

The **Form** view covers profiles, rules and tiers: default profile and session
memory; for each profile the client model policy, sticky, escalation, default
tier and rules (name, tier, conditions, ordering with the arrows, adding and
removing); for tiers, model and effort. Renaming a tier updates every rule and
profile that uses it; renaming the default profile updates `default_profile`.
The form edits the YAML document rather than rewriting it: only the lines you
touch change, and comments, alignment and key order stay as you wrote them.

In the Form, the **Models & prices** section covers the model catalog: rank,
context window, maximum output, what each model accepts (thinking and its
modes, forced `tool_choice`, sampling parameters), the fallback chain and the
prices, including the long-prompt band. Each model shows where its price comes
from: `router.yaml`, the price list bundled with the app (with a button to copy
it into the file), or nowhere, in which case costs are not estimated. Renaming
a model updates the tiers and fallback chains that use it. At the bottom, the
families: the rank to give requested models that are not in the catalog.

The **YAML** view opens `router.yaml` in an editor (CodeMirror) with line
numbers and highlighting:

- the configuration is validated as you type, with the same Rust code the proxy
  uses; an error is marked on the line that causes it;
- warnings for configurations that are valid but suspicious: models without a
  price, or a rule with no conditions that makes the ones after it unreachable;
- when the text is valid, a preview replays the recorded requests (24 hours,
  7 days, 30 days or all) and compares the configuration in the editor with the
  one on disk and with what actually happened: changed decisions, estimated cost
  in the three cases, breakdown by rule, examples of requests that would
  change;
- "Save and apply" saves (keeping a copy in `router.yaml.bak`) and applies the
  configuration without restarting the proxy. If the file changes on disk while
  you have unsaved edits, the app tells you instead of silently overwriting it.

As with `replay`, `last_user_message` rules can only be replayed on requests
recorded with "Log prompt text" on.

**Budgets.** The Status screen shows each budget: how much is used in the
current window, the state (OK, near the limit, used up, with an icon and a
label), what happens at the limit and when the window resets. Rules → Form →
Budgets edits them (limit, USD or requests, window, notification thresholds,
scope, and what to do at the limit); YAML works too. When a threshold is
passed the app shows a system notification. With the proxy stopped, or run
outside the app, the Status screen counts from the log.

**Rules in Git.** To share one configuration across a team, or to keep a
history of it, set a repository in Settings → "Rules in Git" (URL, branch and
the file's path in the repository). The Rules page then has two buttons:

- **Import…** fetches the file from the branch and shows what would change
  compared with the editor. "Load into editor" puts it in the editor as an
  unsaved edit: it is validated and previewed like any other, and applied only
  when you save.
- **Export…** commits the *saved* `router.yaml` (unsaved edits are not
  included, so the button waits until you save) to the branch and pushes it,
  with the message you enter. If the repository already has the same content,
  nothing is committed.

KrinoLM runs your own `git`: SSH keys, the credential helper and the Keychain
work as in a terminal, and the app stores no credentials. Git runs without
prompts and with a 60-second timeout, so a missing credential shows up as
git's error message. Commits use your git identity (`user.name`,
`user.email`). The app works in its own clone, in its data folder, which it
resets to the remote branch before every operation; your working copies are
never touched.

**Proxy settings.** In Settings, under "Proxy": how many attempts to make
per request in active mode (first attempt, fallbacks and the retry with the
original model; 1 turns them off) and the maximum request size, in MiB (64 by
default). When you save, the proxy, if running, restarts with the new values.

**Launcher.** From the Status screen or the menu bar ("Launch Claude Code",
with the most recently used folders) the app opens Claude Code in the chosen
folder, in the configured terminal (Ghostty, Terminal or iTerm2), with
`ANTHROPIC_BASE_URL` set for that session only. In active mode you can pick a
profile: Claude Code is started with `--model router/<profile>`.

- Ghostty: version 1.3 or later is required (AppleScript). On first launch
  macOS asks for Automation permission to control Ghostty. If Ghostty is older
  or the permission is denied, the app falls back to
  `open -na Ghostty --args -e …`.
- Before opening the terminal, the app checks Claude Code's `settings.json`
  files (user, project, local and managed): if one sets a different
  `ANTHROPIC_BASE_URL` in its `env` block, that value would take precedence and
  the session would bypass the proxy, so the app reports it instead of opening.
- The launcher only works on macOS for now.

After changing a command or a type exposed to the frontend, regenerate the
TypeScript types with `npm run bindings`.

### Release

```bash
scripts/release-macos.sh            # universal: Apple silicon + Intel
scripts/release-macos.sh --native   # this Mac's architecture only, faster
```

The script runs the tests, builds the app (`.app` and `.dmg`) and the `krino`
CLI, checks the signature, the Apple Events entitlement and the Automation
prompt text, and writes everything to `dist/<version>/` with `SHA256SUMS`. The
version comes from `src-tauri/tauri.conf.json`.

The app is **ad-hoc signed**, not with an Apple Developer ID:

- on the Mac that built it, it opens normally;
- on another Mac, a downloaded `.dmg` is blocked by Gatekeeper. Open it once
  with right-click → Open, or allow it in System Settings → Privacy & Security
  ("Open Anyway"), or run `xattr -dr com.apple.quarantine
  /Applications/KrinoLM.app`;
- every build has a new signature, so after an update macOS may ask again for
  the Automation permission (to control the terminal). With a Developer ID the
  permission would survive updates: set `signingIdentity` in
  `tauri.conf.json` and the notarization variables, and remove `"-"`.

Status:

| Slice | Contents | Status |
|---|---|---|
| 0 | Menu bar, in-process proxy with start/stop, busy-port detection, settings | ✅ |
| 1 | Live events from the core, reloadable configuration, Status screen | ✅ |
| 2 | Claude Code launcher in Ghostty (or another terminal) with profile | ✅ |
| 3 | Costs dashboard | ✅ |
| 4 | YAML rule editor with validation and `replay` preview | ✅ |
| 5 | Form editor, on the same YAML document | ✅ |
| 6 | Models and prices, advanced settings | ✅ |
| 7 | Start at login, quit warning, signed package | ✅ |

The Claude desktop app does not use `ANTHROPIC_BASE_URL`: it reads the gateway
from its third-party inference configuration (Developer Mode). So it cannot be
"launched with the proxy" like Claude Code; a guided setup will come later.

## What it does (and doesn't do)

- **Byte-for-byte pass-through.** The body reaches Anthropic exactly as the
  client sends it: no re-serialization, so new or unknown fields and beta
  features are not lost. All headers are forwarded except hop-by-hop ones and
  `accept-encoding` (we drop it to receive the stream uncompressed so we can
  read it).
- **Stream tee.** The SSE response is passed to the client chunk by chunk; a
  copy feeds the parser that extracts `usage` (input, output, cache
  write/read), the actual model, the stop reason and errors.
- **Every endpoint is forwarded**: `/v1/messages`,
  `/v1/messages/count_tokens`, `/v1/models` and any other path.
- **Disconnects**: if the client closes mid-stream, the record is saved with
  `completed = 0` and the usage seen up to that point.
- **Unreachable upstream**: a 502 response in Anthropic's error format.
- `GET /_router/health` to check that the proxy is running.

## Privacy

- Credentials are **never** stored: only their kind is recorded (`x-api-key`,
  `bearer`, `none`). A test checks this on the database file.
- Prompt text is **not** stored unless `--log-prompts` is set, and even then
  only the user's last message.
- System prompt, session and `metadata.user_id` are stored only as hashes.

## The Step 1 questions and where to find the answers

| Question | Report section |
|---|---|
| API key or subscription token? | `auth kind` |
| Which endpoints and betas does the client use? | `endpoints`, `anthropic-beta values` |
| How many requests already go to a small model? | `/v1/messages by model` |
| Where does the spend concentrate, how much does the cache matter? | columns `cache_rd`, `hit%`, `cost$` |
| Does the session hash tell conversations apart? | `sessions` (count, duration, requests per session) |

### Manual checks to do

1. **Claude Code auto mode**: check that it works through the proxy.
2. **Thinking across models**: answered by the documentation. When a request
   contains thinking blocks the target model cannot read, the API drops them
   without an error and without billing them. Switching model mid-conversation
   does not fail, but loses the earlier reasoning and the cache: that is why the
   router only chooses at the start of a conversation.

## Useful queries

```sql
-- largest requests (candidates for "huge context")
SELECT requested_model, est_input_tokens, input_tokens + cache_read_tokens AS real_in
FROM requests WHERE path = '/v1/messages' ORDER BY real_in DESC LIMIT 20;

-- estimate vs real count (to tune the characters/tokens heuristic)
SELECT AVG(1.0 * est_input_tokens /
           NULLIF(input_tokens + cache_read_tokens + cache_creation_tokens, 0))
FROM requests WHERE path = '/v1/messages';

-- max_tokens / tools distribution per requested model
SELECT requested_model, max_tokens, tool_count, COUNT(*)
FROM requests WHERE path = '/v1/messages'
GROUP BY 1, 2, 3 ORDER BY 4 DESC;
```

## Prices

Prices are pre-filled with Anthropic's official rates as of 2026-12-15
([pricing page](https://platform.claude.com/docs/en/about-claude/pricing)), in
USD per million tokens:

- in `router.yaml` (`models.*.price`) for the catalog models;
- in `pricing.example.json` also for older models a client may still ask for
  (Opus 5, Sonnet 5, Haiku 4.5). Keys are model-name prefixes; the longest
  wins. Prices from the `--pricing` file take precedence over those in
  `router.yaml`.

To get the cost of all real traffic, pass both:
`report --config router.yaml --pricing pricing.example.json`.

Notes on the calculation:

- **Haiku 5.5 has two bands**: if the prompt (input plus cache reads and
  writes) exceeds 100k tokens, the request pays the higher rate
  (`long_context`). That is why costs are computed request by request.
- `cache_write` is the 5-minute cache rate. If the client uses the 1-hour cache
  (2× input instead of 1.25×), the cost of writes is underestimated: Anthropic's
  response distinguishes the two durations, but the proxy does not read that
  detail yet.
- Fast mode, the Batch API and the 1.1× multiplier for US-only inference are
  not handled.

## Next step

The desktop app plan is complete. Open points: validating active routing on
real Claude Code traffic, a guided setup for the Claude desktop app, and the
1-hour cache rate in cost estimates.
