import { createSignal, Match, onCleanup, onMount, Show, Switch } from "solid-js";
import { listen } from "@tauri-apps/api/event";
import {
  commands,
  type AppSettings_Serialize as AppSettings,
  type ConfigReload,
  type ProxyStatus_Serialize as ProxyStatus,
  type RequestEvent_Serialize as RequestEvent,
} from "./bindings";
import Status from "./Status";
import Settings from "./Settings";

const STATE_LABEL: Record<ProxyStatus["state"], string> = {
  running: "Running",
  stopped: "Stopped",
  external: "External",
  error: "Error",
};

/** Requests kept in memory for the live table. */
const MAX_ROWS = 500;

type Notice = { kind: "ok" | "error"; text: string };

function errorText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : JSON.stringify(e);
}

export default function App() {
  const [page, setPage] = createSignal<"status" | "settings">("status");
  const [status, setStatus] = createSignal<ProxyStatus | null>(null);
  const [settings, setSettings] = createSignal<AppSettings | null>(null);
  const [requests, setRequests] = createSignal<RequestEvent[]>([]);
  const [busy, setBusy] = createSignal(false);
  const [notice, setNotice] = createSignal<Notice | null>(null);

  let noticeTimer: number | undefined;
  const show = (n: Notice) => {
    setNotice(n);
    window.clearTimeout(noticeTimer);
    if (n.kind === "ok") noticeTimer = window.setTimeout(() => setNotice(null), 4000);
  };

  onMount(async () => {
    const unlisteners = await Promise.all([
      listen<ProxyStatus>("proxy-status", (e) => setStatus(e.payload)),
      listen<RequestEvent>("request", (e) => setRequests((r) => [e.payload, ...r].slice(0, MAX_ROWS))),
      listen<ConfigReload>("config-reloaded", (e) =>
        show({ kind: e.payload.ok ? "ok" : "error", text: e.payload.message }),
      ),
    ]);
    onCleanup(() => unlisteners.forEach((u) => u()));
    setSettings(await commands.getSettings());
    setStatus(await commands.getStatus());
    try {
      setRequests(await commands.recentRequests(200));
    } catch {
      // No log yet: the table fills as requests arrive.
    }
  });

  const run = async (action: () => Promise<ProxyStatus>, ok?: string) => {
    setBusy(true);
    setNotice(null);
    try {
      setStatus(await action());
      if (ok) show({ kind: "ok", text: ok });
    } catch (e) {
      show({ kind: "error", text: errorText(e) });
    } finally {
      setBusy(false);
    }
  };

  const reload = async () => {
    setBusy(true);
    try {
      await commands.reloadConfig(); // the outcome arrives as a config-reloaded event
    } catch (e) {
      show({ kind: "error", text: errorText(e) });
    } finally {
      setBusy(false);
    }
  };

  const update = <K extends keyof AppSettings>(key: K, value: AppSettings[K]) =>
    setSettings((s) => (s ? { ...s, [key]: value } : s));

  return (
    <main>
      <header>
        <h1>llm-router</h1>
        <Show when={status()}>
          {(st) => <span class={`badge ${st().state}`}>{STATE_LABEL[st().state]}</span>}
        </Show>
        <nav>
          <button class={`tab ${page() === "status" ? "active" : ""}`} onClick={() => setPage("status")}>
            Status
          </button>
          <button class={`tab ${page() === "settings" ? "active" : ""}`} onClick={() => setPage("settings")}>
            Settings
          </button>
        </nav>
      </header>

      <Show when={notice()}>
        {(n) => (
          <p class={`notice ${n().kind}`} onClick={() => setNotice(null)}>
            {n().text}
          </p>
        )}
      </Show>

      <Switch>
        <Match when={page() === "status"}>
          <Status
            status={status()}
            requests={requests()}
            busy={busy()}
            onStart={() => run(commands.startProxy)}
            onStop={() => run(commands.stopProxy)}
            onReload={reload}
          />
        </Match>
        <Match when={page() === "settings" && settings()}>
          {(s) => (
            <Settings
              settings={s()}
              busy={busy()}
              onChange={update}
              onSave={() => run(() => commands.saveSettings(s()), "Settings saved.")}
            />
          )}
        </Match>
      </Switch>
    </main>
  );
}
