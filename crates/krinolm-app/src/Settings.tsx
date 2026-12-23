import { createResource, createSignal, For, type JSX, Show } from "solid-js";
import {
  type AppMode,
  type Appearance,
  type AppSettings_Serialize as AppSettings,
  commands,
  type ProxyStatus_Serialize as ProxyStatus,
  type TerminalKind,
} from "./bindings";

const MODES: { value: AppMode; label: string; help: string }[] = [
  { value: "observe", label: "Observe", help: "Forwards every request unchanged and logs it." },
  { value: "shadow", label: "Shadow", help: "Logs the model the router would choose, without applying it." },
  { value: "active", label: "Active", help: "Sends each new conversation to the model the rules choose." },
];

const APPEARANCES: { value: Appearance; label: string }[] = [
  { value: "system", label: "System" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

/** Settings edited on this page, to count unsaved changes. */
const EDITED: (keyof AppSettings)[] = [
  "mode",
  "log_prompts",
  "listen",
  "upstream",
  "autostart_proxy",
  "max_attempts",
  "max_request_mb",
  "config_path",
  "db_path",
  "terminal",
  "confirm_quit",
  "git",
];

type Props = {
  settings: AppSettings;
  /** As last loaded or saved. */
  saved: AppSettings | null;
  status: ProxyStatus | null;
  busy: boolean;
  onChange: <K extends keyof AppSettings>(key: K, value: AppSettings[K]) => void;
  /** Applied immediately, outside the save bar. */
  onAppearance: (a: Appearance) => void;
  onRevert: () => void;
  onSave: () => void;
};

/** One setting: label and explanation on the left, the control on the right. */
function Row(props: { label: string; hint?: JSX.Element; for?: string; children: JSX.Element; wide?: boolean }) {
  return (
    <div class={`setting ${props.wide ? "wide" : ""}`}>
      <div class="setting-text">
        <label class="setting-label" for={props.for}>
          {props.label}
        </label>
        <Show when={props.hint}>
          <p class="setting-hint">{props.hint}</p>
        </Show>
      </div>
      <div class="setting-control">{props.children}</div>
    </div>
  );
}

function Group(props: { title: string; id: string; intro?: string; children: JSX.Element }) {
  return (
    <section class="settings-group" aria-labelledby={`g-${props.id}`}>
      <h2 id={`g-${props.id}`}>{props.title}</h2>
      <Show when={props.intro}>
        <p class="group-intro">{props.intro}</p>
      </Show>
      <div class="group-body">{props.children}</div>
    </section>
  );
}

function Toggle(props: { id: string; checked: boolean; disabled?: boolean; onChange: (v: boolean) => void }) {
  return (
    <input
      id={props.id}
      class="toggle"
      type="checkbox"
      role="switch"
      checked={props.checked}
      disabled={props.disabled}
      onChange={(e) => props.onChange(e.currentTarget.checked)}
    />
  );
}

export default function Settings(props: Props) {
  const s = () => props.settings;
  const changed = () =>
    props.saved ? EDITED.filter((k) => JSON.stringify(s()[k]) !== JSON.stringify(props.saved![k])).length : 0;
  const running = () => props.status?.state === "running";
  const text = (key: "listen" | "upstream" | "config_path" | "db_path") => (e: { currentTarget: HTMLInputElement }) =>
    props.onChange(key, e.currentTarget.value);
  const git = (key: "url" | "branch" | "path") => (e: { currentTarget: HTMLInputElement }) =>
    props.onChange("git", { ...s().git, [key]: e.currentTarget.value });

  return (
    <form
      class="settings"
      onSubmit={(e) => {
        e.preventDefault();
        props.onSave();
      }}
    >
      <Group title="Routing" id="routing">
        <Row label="Mode" hint={MODES.find((m) => m.value === s().mode)?.help}>
          <div class="segmented mode-picker" role="radiogroup" aria-label="Mode">
            <For each={MODES}>
              {(m) => (
                <button
                  type="button"
                  role="radio"
                  aria-checked={s().mode === m.value}
                  class={s().mode === m.value ? "active" : ""}
                  onClick={() => props.onChange("mode", m.value)}
                >
                  {m.label}
                </button>
              )}
            </For>
          </div>
        </Row>
        <Row
          label="Log prompt text"
          for="log-prompts"
          hint="Stores the last message you typed in each request, in the local log. Needed to preview keyword rules on past traffic."
        >
          <Toggle id="log-prompts" checked={s().log_prompts} onChange={(v) => props.onChange("log_prompts", v)} />
        </Row>
      </Group>

      <Group title="Proxy" id="proxy">
        <Row label="Listen address" for="listen" hint="Claude Code connects here (ANTHROPIC_BASE_URL).">
          <input id="listen" class="mono" value={s().listen} onInput={text("listen")} />
        </Row>
        <Row label="Upstream" for="upstream" hint="Where requests go when they are not routed to another provider.">
          <input id="upstream" class="mono" value={s().upstream} onInput={text("upstream")} />
        </Row>
        <Row label="Start with the app" for="autostart">
          <Toggle id="autostart" checked={s().autostart_proxy} onChange={(v) => props.onChange("autostart_proxy", v)} />
        </Row>
        <Row
          label="Attempts per request"
          for="attempts"
          hint="Active mode: the first try plus fallbacks and the retry as sent. 1 turns both off."
        >
          <input
            id="attempts"
            class="num"
            type="number"
            min="1"
            max="5"
            value={s().max_attempts}
            onInput={(e) => props.onChange("max_attempts", Number(e.currentTarget.value))}
          />
        </Row>
        <Row label="Largest request" for="max-mb" hint="Bigger requests are refused with a 413.">
          <span class="with-unit">
            <input
              id="max-mb"
              class="num"
              type="number"
              min="1"
              max="1024"
              value={s().max_request_mb}
              onInput={(e) => props.onChange("max_request_mb", Number(e.currentTarget.value))}
            />
            <span>MiB</span>
          </span>
        </Row>
      </Group>

      <Group title="Files" id="files">
        <Row
          label="Rules"
          for="config-path"
          hint="router.yaml. Created from the example if missing; edits on disk apply within seconds."
          wide
        >
          <input id="config-path" class="mono" value={s().config_path} onInput={text("config_path")} />
        </Row>
        <Row label="Request log" for="db-path" hint="SQLite database with every request." wide>
          <input id="db-path" class="mono" value={s().db_path} onInput={text("db_path")} />
        </Row>
      </Group>

      <Group title="Claude Code" id="claude-code">
        <Row label="Terminal" for="terminal" hint="Where “Launch Claude Code” opens a session.">
          <select
            id="terminal"
            value={s().terminal}
            onChange={(e) => props.onChange("terminal", e.currentTarget.value as TerminalKind)}
          >
            <option value="ghostty">Ghostty</option>
            <option value="terminal">Terminal</option>
            <option value="iterm2">iTerm2</option>
          </select>
        </Row>
      </Group>

      <Group title="App" id="app">
        <Row
          label="Appearance"
          hint={s().appearance === "system" ? "Follows macOS: light or dark." : "Applies immediately."}
        >
          <div class="segmented mode-picker" role="radiogroup" aria-label="Appearance">
            <For each={APPEARANCES}>
              {(a) => (
                <button
                  type="button"
                  role="radio"
                  aria-checked={s().appearance === a.value}
                  class={s().appearance === a.value ? "active" : ""}
                  onClick={() => props.onAppearance(a.value)}
                >
                  {a.label}
                </button>
              )}
            </For>
          </div>
        </Row>
        <LoginItem />
        <Row
          label="Ask before quitting"
          for="confirm-quit"
          hint="When Claude Code used the proxy in the last 30 minutes: its sessions fail while KrinoLM is closed."
        >
          <Toggle id="confirm-quit" checked={s().confirm_quit} onChange={(v) => props.onChange("confirm_quit", v)} />
        </Row>
      </Group>

      <Group
        title="Rules in Git"
        id="git"
        intro="Import router.yaml from a repository, or export it there, from the Rules page. KrinoLM uses your git and its credentials, and stores none."
      >
        <Row label="Repository" for="git-url" wide>
          <input
            id="git-url"
            class="mono"
            placeholder="git@github.com:team/krinolm-config.git"
            value={s().git.url}
            onInput={git("url")}
          />
        </Row>
        <Row label="Branch" for="git-branch">
          <input id="git-branch" class="mono" value={s().git.branch} onInput={git("branch")} />
        </Row>
        <Row label="File in the repository" for="git-path">
          <input id="git-path" class="mono" value={s().git.path} onInput={git("path")} />
        </Row>
      </Group>

      <Show when={changed() > 0}>
        <div class="save-bar" role="region" aria-label="Unsaved changes">
          <p>
            {changed() === 1 ? "1 unsaved change" : `${changed()} unsaved changes`}
            {running() ? ". Saving restarts the proxy." : "."}
          </p>
          <button type="button" class="secondary" disabled={props.busy} onClick={props.onRevert}>
            Revert
          </button>
          <button type="submit" disabled={props.busy}>
            Save changes
          </button>
        </div>
      </Show>
    </form>
  );
}

/** A macOS login item: applied as soon as it is switched, not on Save. */
function LoginItem() {
  const [enabled, { mutate }] = createResource(() => commands.getLoginItem().catch(() => false));
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  return (
    <Row
      label="Open at login"
      for="login-item"
      hint={
        <>
          Starts KrinoLM in the menu bar when you log in. Applies immediately, for the copy of the app that is running:
          install it in Applications first.
          <Show when={error()}>
            <span class="error block">{error()}</span>
          </Show>
        </>
      }
    >
      <Toggle
        id="login-item"
        checked={enabled() ?? false}
        disabled={busy() || enabled.loading}
        onChange={async (want) => {
          setBusy(true);
          setError(null);
          try {
            mutate(await commands.setLoginItem(want));
          } catch (err) {
            setError(String(err));
            mutate(!want);
          } finally {
            setBusy(false);
          }
        }}
      />
    </Row>
  );
}
