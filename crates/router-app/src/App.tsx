import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { listen } from "@tauri-apps/api/event";
import {
  commands,
  type AppMode,
  type AppSettings_Serialize as AppSettings,
  type ProxyStatus_Serialize as ProxyStatus,
  type TerminalKind,
} from "./bindings";

const STATE_LABEL: Record<ProxyStatus["state"], string> = {
  running: "Running",
  stopped: "Stopped",
  external: "External",
  error: "Error",
};

const MODE_HELP: Record<AppMode, string> = {
  observe: "Forward and log only.",
  shadow: "Log what the router would choose, without applying it.",
  active: "Route requests to the chosen model.",
};

function errorText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}

export default function App() {
  const [status, setStatus] = createSignal<ProxyStatus | null>(null);
  const [settings, setSettings] = createSignal<AppSettings | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [notice, setNotice] = createSignal<{ kind: "ok" | "error"; text: string } | null>(null);
  const [copied, setCopied] = createSignal(false);

  onMount(async () => {
    const unlisten = await listen<ProxyStatus>("proxy-status", (e) => setStatus(e.payload));
    onCleanup(unlisten);
    setSettings(await commands.getSettings());
    setStatus(await commands.getStatus());
  });

  const run = async (action: () => Promise<ProxyStatus>, ok?: string) => {
    setBusy(true);
    setNotice(null);
    try {
      setStatus(await action());
      if (ok) setNotice({ kind: "ok", text: ok });
    } catch (e) {
      setNotice({ kind: "error", text: errorText(e) });
    } finally {
      setBusy(false);
    }
  };

  const update = <K extends keyof AppSettings>(key: K, value: AppSettings[K]) =>
    setSettings((s) => (s ? { ...s, [key]: value } : s));

  const launchCommand = () => `ANTHROPIC_BASE_URL=http://${status()?.listen ?? "127.0.0.1:8787"} claude`;

  const copy = async () => {
    await navigator.clipboard.writeText(launchCommand());
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };

  return (
    <main>
      <header>
        <h1>llm-router</h1>
        <Show when={status()}>
          {(st) => <span class={`badge ${st().state}`}>{STATE_LABEL[st().state]}</span>}
        </Show>
      </header>

      <section class="card">
        <h2>Proxy</h2>
        <Show when={status()} fallback={<p class="muted">Loading…</p>}>
          {(st) => (
            <>
              <dl>
                <dt>Address</dt>
                <dd><code>{st().listen}</code></dd>
                <dt>Mode</dt>
                <dd>{st().mode ?? "—"}</dd>
              </dl>
              <Show when={st().message}>
                <p class={st().state === "error" ? "error" : "muted"}>{st().message}</p>
              </Show>
              <div class="actions">
                <Show
                  when={st().state === "running"}
                  fallback={
                    <button disabled={busy() || st().state === "external"} onClick={() => run(commands.startProxy)}>
                      Start proxy
                    </button>
                  }
                >
                  <button class="secondary" disabled={busy()} onClick={() => run(commands.stopProxy)}>
                    Stop proxy
                  </button>
                </Show>
              </div>
            </>
          )}
        </Show>
      </section>

      <section class="card">
        <h2>Use it from Claude Code</h2>
        <p class="muted">
          Until the launcher is ready, start Claude Code from a terminal with:
        </p>
        <div class="command">
          <code>{launchCommand()}</code>
          <button class="secondary small" onClick={copy}>{copied() ? "Copied" : "Copy"}</button>
        </div>
        <p class="muted small">
          If your Claude Code <code>settings.json</code> sets <code>ANTHROPIC_BASE_URL</code> in its{" "}
          <code>env</code> block, that value wins over the terminal. Check with <code>/status</code>.
        </p>
      </section>

      <Show when={settings()}>
        {(s) => (
          <section class="card">
            <h2>Settings</h2>
            <form
              onSubmit={(e) => {
                e.preventDefault();
                run(() => commands.saveSettings(s()), "Settings saved. A running proxy was restarted.");
              }}
            >
              <label>
                Mode
                <select value={s().mode} onChange={(e) => update("mode", e.currentTarget.value as AppMode)}>
                  <option value="observe">observe</option>
                  <option value="shadow">shadow</option>
                  <option value="active">active</option>
                </select>
                <span class="hint">{MODE_HELP[s().mode]}</span>
              </label>
              <label>
                Listen address
                <input value={s().listen} onInput={(e) => update("listen", e.currentTarget.value)} />
              </label>
              <label>
                Router config
                <input value={s().config_path} onInput={(e) => update("config_path", e.currentTarget.value)} />
                <span class="hint">Created from the example on first start if missing.</span>
              </label>
              <label>
                Request log (SQLite)
                <input value={s().db_path} onInput={(e) => update("db_path", e.currentTarget.value)} />
              </label>
              <label>
                Upstream
                <input value={s().upstream} onInput={(e) => update("upstream", e.currentTarget.value)} />
              </label>
              <label>
                Terminal for Claude Code
                <select value={s().terminal} onChange={(e) => update("terminal", e.currentTarget.value as TerminalKind)}>
                  <option value="ghostty">Ghostty</option>
                  <option value="terminal">Terminal</option>
                  <option value="iterm2">iTerm2</option>
                </select>
              </label>
              <label class="check">
                <input
                  type="checkbox"
                  checked={s().log_prompts}
                  onChange={(e) => update("log_prompts", e.currentTarget.checked)}
                />
                Log prompt text (needed to replay keyword rules; stored in the local log)
              </label>
              <label class="check">
                <input
                  type="checkbox"
                  checked={s().autostart_proxy}
                  onChange={(e) => update("autostart_proxy", e.currentTarget.checked)}
                />
                Start the proxy when the app starts
              </label>
              <div class="actions">
                <button type="submit" disabled={busy()}>Save</button>
              </div>
            </form>
          </section>
        )}
      </Show>

      <Show when={notice()}>
        {(n) => <p class={`notice ${n().kind}`}>{n().text}</p>}
      </Show>
    </main>
  );
}
