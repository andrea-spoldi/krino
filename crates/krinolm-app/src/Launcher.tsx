import { createEffect, createSignal, For, Show } from "solid-js";
import {
  commands,
  type AppSettings_Serialize as AppSettings,
  type LaunchModel,
  type ProfilesInfo,
  type ProxyStatus_Serialize as ProxyStatus,
} from "./bindings";

type Props = {
  status: ProxyStatus | null;
  settings: AppSettings;
  profiles: ProfilesInfo | null;
  onNotice: (ok: boolean, text: string) => void;
};

const TERMINAL_LABEL: Record<AppSettings["terminal"], string> = {
  ghostty: "Ghostty",
  terminal: "Terminal",
  iterm2: "iTerm2",
};

function encode(m: LaunchModel): string {
  return m.kind === "profile" ? `profile:${m.name}` : m.kind;
}

function decode(v: string): LaunchModel {
  if (v.startsWith("profile:")) return { kind: "profile", name: v.slice("profile:".length) };
  return v === "client_model" ? { kind: "client_model" } : { kind: "default_profile" };
}

function shellQuote(s: string): string {
  return /^[A-Za-z0-9_\-./:=@%+,]+$/.test(s) ? s : `'${s.replace(/'/g, `'\\''`)}'`;
}

export default function Launcher(props: Props) {
  const [dir, setDir] = createSignal(props.settings.recent_dirs[0] ?? "");
  const [choice, setChoice] = createSignal(encode(props.settings.launch_model));
  const [busy, setBusy] = createSignal(false);
  const [copied, setCopied] = createSignal(false);

  // Follow changes made elsewhere (e.g. a launch from the menu bar).
  createEffect(() => setChoice(encode(props.settings.launch_model)));

  const active = () => props.status?.mode === "active";
  const ready = () => props.status?.state === "running" || props.status?.state === "external";

  /** The --model the launch will use, as the backend decides it. */
  const model = (): string | null => {
    const m = decode(choice());
    if (!active() || m.kind === "client_model") return null;
    if (m.kind === "profile") return `router/${m.name}`;
    return props.profiles ? `router/${props.profiles.default_profile}` : null;
  };

  const manualCommand = () => {
    const base = `ANTHROPIC_BASE_URL=http://${props.status?.listen ?? "127.0.0.1:8787"} claude`;
    const withModel = model() ? `${base} --model ${shellQuote(model()!)}` : base;
    return dir() ? `cd ${shellQuote(dir())} && ${withModel}` : withModel;
  };

  const pick = async () => {
    const picked = await commands.pickFolder();
    if (picked) setDir(picked);
  };

  const launch = async () => {
    setBusy(true);
    try {
      props.onNotice(true, await commands.launchClaudeCode(dir(), decode(choice())));
    } catch (e) {
      props.onNotice(false, typeof e === "string" ? e : String(e));
    } finally {
      setBusy(false);
    }
  };

  const copy = async () => {
    await navigator.clipboard.writeText(manualCommand());
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };

  return (
    <section class="card">
      <h2>Launch Claude Code</h2>
      <div class="launcher">
        <label>
          Folder
          <div class="input-row">
            <input
              value={dir()}
              placeholder="/path/to/project"
              onInput={(e) => setDir(e.currentTarget.value)}
            />
            <button class="secondary" type="button" onClick={pick}>
              Choose…
            </button>
          </div>
        </label>
        <Show when={props.settings.recent_dirs.length > 0}>
          <div class="chips">
            <For each={props.settings.recent_dirs}>
              {(d) => (
                <button
                  type="button"
                  class={`chip ${d === dir() ? "active" : ""}`}
                  title={d}
                  onClick={() => setDir(d)}
                >
                  {d.split("/").filter(Boolean).slice(-1)[0] ?? d}
                </button>
              )}
            </For>
          </div>
        </Show>
        <label>
          Model
          <select value={choice()} onChange={(e) => setChoice(e.currentTarget.value)} disabled={!active()}>
            <option value="default_profile">
              Default profile{props.profiles ? ` (router/${props.profiles.default_profile})` : ""}
            </option>
            <For each={props.profiles?.profiles ?? []}>
              {(p) => <option value={`profile:${p}`}>router/{p}</option>}
            </For>
            <option value="client_model">Claude Code's own model</option>
          </select>
          <span class="hint">
            <Show
              when={active()}
              fallback="Router profiles apply in active mode only: Claude Code will use its own model, and the router applies the default profile to it."
            >
              With a profile, Claude Code's main model becomes router/&lt;profile&gt;. Its background calls keep their
              own models and follow the default profile.
            </Show>
          </span>
        </label>
        <div class="actions">
          <button disabled={busy() || !ready() || !dir()} onClick={launch}>
            Open in {TERMINAL_LABEL[props.settings.terminal]}
          </button>
          <Show when={!ready()}>
            <span class="hint">Start the proxy first.</span>
          </Show>
        </div>
      </div>

      <details>
        <summary class="muted small">Or run it yourself</summary>
        <div class="command">
          <code>{manualCommand()}</code>
          <button class="secondary small" onClick={copy}>{copied() ? "Copied" : "Copy"}</button>
        </div>
      </details>
      <p class="muted small">
        If a Claude Code <code>settings.json</code> sets <code>ANTHROPIC_BASE_URL</code> in its <code>env</code> block,
        that value wins over the terminal: the launcher checks this and tells you before opening.
      </p>
    </section>
  );
}
