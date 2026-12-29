# KrinoLM

*The right model for every task.*

Local proxy between IDE/agents and the Anthropic API that picks the Claude model per task.
Scope: routing among Claude models (Haiku / Sonnet / Opus), served by Anthropic and optionally by Claude in Amazon Bedrock (`bedrock-mantle`) as a second provider.

## Status
- Step 1 ✅ observation proxy: byte-for-byte pass-through, SSE usage tee, SQLite log, `report`
- Step 2 ✅ shadow routing: YAML rules engine, decisions logged but NOT applied
- Step 3 ✅ active routing: model rewrite + request adaptation (`adapt.rs`), retry original on 400, `fallback_to` on 429/5xx/529, `router/*` in `/v1/models`, sessions restored from the DB after restart. Needs real-world validation with Claude Code.
- `replay` ✅ re-runs a config over the log (time-simulated sticky sessions); text rules need `--log-prompts` data
- Desktop app (`crates/krinolm-app`, Tauri 2 + SolidJS + tauri-specta): Slice 0 ✅ (menu bar, in-process proxy, external-instance detection, settings), Slice 1 ✅ (live request events with cost estimates, config hot reload on file change, Status screen), Slice 2 ✅ (Claude Code launcher: Ghostty via AppleScript with `open -e` fallback, Terminal, iTerm2; recent folders in the tray menu; settings.json override check), Slice 3 ✅ (Costs page: totals, cost over time vs requested models, by model/rule/route, built on `krinolm_core::dashboard`). Slice 4 ✅ (Rules page: CodeMirror YAML editor, live validation with line markers via `RouterConfig::check`, warnings, replay preview edited vs on-disk vs actual, save with `.bak` + hot reload). Slice 5 ✅ (Form view of profiles/rules/tiers editing the YAML Document via `src/configDoc.ts`: only changed lines are rewritten, comments and alignment kept; tier/profile renames follow references). Slice 6 ✅ (Models & prices section of the Form: capabilities, fallback chain, prices incl. long-context band with bundled-price source and copy; model renames follow tiers and fallbacks; families; Advanced settings `max_attempts` and `max_request_mb` passed to `ProxyConfig`). Slice 7 ✅ (login item via tauri-plugin-autostart LaunchAgent with `--hidden`, window starts hidden and is shown unless launched at login, every exit path goes through `quit::request_quit` with a confirmation when the proxy handled requests in the last 30 min, ad-hoc signed bundle with Apple Events entitlement + `NSAppleEventsUsageDescription`, `scripts/release-macos.sh`). Rules in Git ✅ (`gitsync.rs`: import into the editor with a diff, export of the saved file as commit + push to the configured branch, via the system `git` in an app-owned clone). Budgets ✅ (`budget.rs`: calendar windows in local time via SQLite date functions, counters rebuilt from the log and fed by a store observer, soft notifications, enforce via `BudgetGate` in the engine: downgrade new conversations only, block with a 400; app: notifications, Status card, Form section). Bedrock provider ✅ (`providers.rs`: `bedrock_mantle` models as catalog entries with `provider` + `upstream_model`, SigV4 signed with credentials from the AWS CLI or a bearer key from an env var, fallback across providers, `provider` column). Sidebar navigation ✅ (`Sidebar.tsx`: pages + always-visible proxy block with railway-switch mark per mode, budget flag; Settings grouped with a save bar for unsaved changes; Appearance System/Light/Dark via `set_appearance` → `WebviewWindow::set_theme`, CSS follows `prefers-color-scheme`). Plan in README.

## Stack
Rust 2021, Cargo workspace. axum 0.8 + reqwest 0.12 (rustls), tokio, rusqlite (bundled), serde_yaml, regex, clap.

## Layout
- `crates/krinolm-core` — library: `proxy` (forward, tee, retries), `features`, `usage` (SSE parser), `router_config` + `routing` (rules engine), `adapt` (request rewrite for the chosen model), `store` (SQLite + migrations, session history), `report`, `replay` (re-run a config over the log), `events` (live `RequestEvent`s + `recent()`), `dashboard` (cost aggregation for the app), `budget` (budget counters, notifications, `BudgetGate`), `providers` (Bedrock mantle: request preparation, SigV4, AWS CLI credentials), `server` (start/stop/reload/subscribe)
- `crates/krinolm-cli` — binary `krino`: `serve`, `report`, `replay`, `check-config`, `explain`
- `crates/krinolm-app` — desktop app: SolidJS frontend in `src/` (typed IPC in generated `src/bindings.ts`), Rust in `src-tauri/` (`host.rs` runs the proxy via `krinolm_core::server`, `settings.rs`, `launcher.rs` (pure: quoting, launch plans, override check), `tray.rs` (rebuildable menu), `rules.rs` (config read/check/preview/save), `quit.rs` (quit confirmation), `gitsync.rs` (router.yaml import/export via git), commands in `lib.rs`). Not a default workspace member: root `cargo test` skips it.
- `router.example.yaml` — reference config; a unit test loads it, keep it valid

## Commands
- Build: `cargo build`
- Test: `cargo test` (unit + e2e against a fake Anthropic upstream in `crates/krinolm-core/tests/proxy_e2e.rs`)
- Lint/format: `cargo clippy --all-targets` and `cargo fmt` — must be clean before finishing
- Run: `cargo run -p krinolm-cli -- serve --mode shadow|active --config router.yaml --db ~/.krinolm/log.db`
- Try a rule: `cargo run -p krinolm-cli -- explain --config router.example.yaml body.json`
- Report: `cargo run -p krinolm-cli -- report --db ~/.krinolm/log.db --config router.yaml`
- App: `cd crates/krinolm-app && npm install && npm run tauri dev`; app tests `cargo test -p krinolm-app`; frontend check `npm run build`; frontend unit tests `npm test` (vitest, node env, `src/**/*.test.ts`)
- After changing a Tauri command or a type it exposes: `npm run bindings` (regenerates `src/bindings.ts`), never edit that file by hand
- Reload the config of a running `serve`: `kill -HUP <pid>`
- Release (macOS): `scripts/release-macos.sh [--native]` → `dist/<version>/`
- Replay a config over the log: `cargo run -p krinolm-cli -- replay --db ~/.krinolm/log.db --config router.yaml`

## Invariants (do not break)
- In observe/shadow mode, and in active mode when the decision keeps the requested model with nothing to adapt, the request body is forwarded **exactly** as received: never re-serialize it (e2e tests check this).
- In active mode only `adapt::rewrite` may change a request body; every change is recorded in `adaptations`. serde_json `preserve_order` must stay on so unknown fields and key order survive a rewrite.
- Retries/fallbacks only before any byte reaches the client; max `max_attempts` upstream calls.
- The router picks a model only at the start of a conversation; never move a conversation down, and never move an unknown in-progress conversation (`conversation_in_progress`).
- Forward all headers except hop-by-hop and `accept-encoding`; forward all paths, not just `/v1/messages`.
- Logged `features_json` must stay deserializable by newer versions (`RequestFeatures` uses `#[serde(default)]`): add fields, never rename or remove them.
- Never store credentials (only `auth_kind`). Never store prompt text unless `--log-prompts`. Hash system prompt, session key and `metadata.user_id`.
- Listen on loopback only unless `--allow-remote`.
- Model capabilities (thinking modes, forced tool use, sampling params) come from Anthropic's model docs: when docs say nothing, default to the conservative value and say so in a comment.
- `krinolm-core` must stay UI-agnostic: no Tauri or CLI dependencies in it. The app and the CLI both start the proxy through `krinolm_core::server`.
- `Engine::reload` swaps the compiled config but keeps sticky sessions; never reset sessions on reload.
- Types sent to the frontend (`events::RequestEvent`, app structs) avoid `i64`/`u64` (specta rejects BigInt): use `u32`/`f64`. `krinolm-core` derives `specta::Type` only behind its `specta` feature.
- The launcher never writes Claude Code's settings: `ANTHROPIC_BASE_URL` is set only for the launched session. Keep launch-plan building pure and unit-tested; only `launcher::run` executes processes (macOS only).
- Charts follow the dataviz skill: one $ axis, series colors are the validated categorical slots in `styles.css` (`--series-1/2`, light and dark), legend + direct labels, hover tooltip, a table view. Re-run the palette validator if you change them.
- Form edits on router.yaml go through `configDoc.edit` (yaml Document + line splice). Never rebuild the file from a JS object: it would drop the user's comments and formatting.
- Every way of quitting the app (tray, Cmd+Q, app menu) goes through `quit::request_quit`; `RunEvent::ExitRequested` is prevented until it has run. Never call `app.exit` elsewhere.
- The launcher needs Apple Events: keep `Entitlements.plist` (automation.apple-events) and `NSAppleEventsUsageDescription` in `src-tauri/Info.plist`; the release script checks both.
- Git: always the user's `git` binary, non-interactive (`GIT_TERMINAL_PROMPT=0`, SSH `BatchMode`) with a timeout; never store or ask for credentials. Work only in the app-owned clone (`app_data_dir/git/<hash>`), reset before each operation. Validate URL, branch and path (`GitSource::validate`) so they cannot act as git options or escape the clone. Import never writes the config: it goes through the editor and the normal save.
- Budgets: enforcement happens only through `BudgetGate` inside `Engine::decide`; a budget may move only a *new* conversation (never a running one), never to a bigger model or one that does not fit, and only in active mode does a block reach the client. Blocked requests are logged with `error_type = budget_exceeded` and do not count.
- Providers: never store provider credentials (AWS CLI or env var, in memory only) and never send the client's Anthropic credentials to a provider. Only `adapt::rewrite` changes the model id (to `upstream_model`); the log records the catalog name in `response_model` plus the `provider` column. `count_tokens` stays with Anthropic. The SigV4 code is checked against the AWS test suite vectors: keep those tests.
- Config validation for editors goes through `RouterConfig::check` (same rules as the proxy, plus a line when it can be located); never validate config in TypeScript.
- Saving the config: atomic write + `.bak`, then `mark_config_seen` so the file watcher does not reload it twice.
- Tauri commands only need `#[tauri::command]` (tauri-specta rc.30 reads Tauri's metadata); keep `specta`/`tauri-specta`/`specta-typescript` pinned with `=`.

## Guardrails
- DB schema: never alter or drop existing columns. New columns go in `ADDED_COLUMNS` in `store.rs` (applied automatically to old databases); add a migration test.
- Don't hardcode model limits or prices in code: they live in `router.example.yaml` / `pricing.example.json`, sourced from Anthropic's pricing and model pages (dated in the file header). Update the date when you refresh them.
- Config structs use `deny_unknown_fields`: a typo must fail loudly. Keep it that way for new fields.
- Ask before adding dependencies or changing the public API of `krinolm-core`.
- Never push to main or force push without asking.

## Conventions
- Naming: product "KrinoLM", CLI `krino`, technical ids `krinolm`. Keep `router/<profile>`, `router.yaml` and `/_router/health` as they are.
- Code, comments, log messages and README in English.
- Every new rule condition or routing behaviour gets a unit test in `routing.rs`; every proxy behaviour gets an e2e test.
- Log one info line per request (`log_line` in `proxy.rs`); details at debug level.

## Reference docs
- Usage, config reference, cost-estimate assumptions: @README.md
- Example config with all profiles and rules: @router.example.yaml

## Keeping this current
- Update **Status** when a step is completed.
- When you get corrected twice on the same thing, propose adding a line here.
- Use /memory to edit this file directly.
