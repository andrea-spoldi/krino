import { createResource, createSignal, Show } from "solid-js";
import { type AppMode, type AppSettings_Serialize as AppSettings, commands, type TerminalKind } from "./bindings";

const MODE_HELP: Record<AppMode, string> = {
  observe: "Forward and log only.",
  shadow: "Log what the router would choose, without applying it.",
  active: "Route requests to the chosen model.",
};

type Props = {
  settings: AppSettings;
  busy: boolean;
  onChange: <K extends keyof AppSettings>(key: K, value: AppSettings[K]) => void;
  onSave: () => void;
};

export default function Settings(props: Props) {
  const s = () => props.settings;
  return (
    <section class="card">
      <h2>Settings</h2>
      <form
        onSubmit={(e) => {
          e.preventDefault();
          props.onSave();
        }}
      >
        <label>
          Mode
          <select value={s().mode} onChange={(e) => props.onChange("mode", e.currentTarget.value as AppMode)}>
            <option value="observe">observe</option>
            <option value="shadow">shadow</option>
            <option value="active">active</option>
          </select>
          <span class="hint">{MODE_HELP[s().mode]}</span>
        </label>
        <label>
          Listen address
          <input value={s().listen} onInput={(e) => props.onChange("listen", e.currentTarget.value)} />
        </label>
        <label>
          Router config
          <input value={s().config_path} onInput={(e) => props.onChange("config_path", e.currentTarget.value)} />
          <span class="hint">
            Created from the example on first start if missing. Changes to the file are applied automatically.
          </span>
        </label>
        <label>
          Request log (SQLite)
          <input value={s().db_path} onInput={(e) => props.onChange("db_path", e.currentTarget.value)} />
        </label>
        <label>
          Upstream
          <input value={s().upstream} onInput={(e) => props.onChange("upstream", e.currentTarget.value)} />
        </label>
        <label>
          Terminal for Claude Code
          <select value={s().terminal} onChange={(e) => props.onChange("terminal", e.currentTarget.value as TerminalKind)}>
            <option value="ghostty">Ghostty</option>
            <option value="terminal">Terminal</option>
            <option value="iterm2">iTerm2</option>
          </select>
        </label>
        <label class="check">
          <input
            type="checkbox"
            checked={s().log_prompts}
            onChange={(e) => props.onChange("log_prompts", e.currentTarget.checked)}
          />
          Log prompt text (needed to replay keyword rules; stored in the local log)
        </label>
        <label class="check">
          <input
            type="checkbox"
            checked={s().autostart_proxy}
            onChange={(e) => props.onChange("autostart_proxy", e.currentTarget.checked)}
          />
          Start the proxy when the app starts
        </label>
        <LoginItem />
        <label class="check">
          <input
            type="checkbox"
            checked={s().confirm_quit}
            onChange={(e) => props.onChange("confirm_quit", e.currentTarget.checked)}
          />
          Ask before quitting if Claude Code used the proxy in the last 30 minutes
        </label>
        <fieldset class="git-settings">
          <legend>Rules in Git</legend>
          <p class="hint">
            Import router.yaml from a repository, or export it there, from the Rules page. KrinoLM runs your git, with
            your SSH keys and credential helper, and stores no credentials.
          </p>
          <label>
            Repository
            <input
              placeholder="git@github.com:team/krinolm-config.git"
              value={s().git.url}
              onInput={(e) => props.onChange("git", { ...s().git, url: e.currentTarget.value })}
            />
          </label>
          <div class="form-row">
            <label>
              Branch
              <input
                value={s().git.branch}
                onInput={(e) => props.onChange("git", { ...s().git, branch: e.currentTarget.value })}
              />
            </label>
            <label>
              File in the repository
              <input
                value={s().git.path}
                onInput={(e) => props.onChange("git", { ...s().git, path: e.currentTarget.value })}
              />
            </label>
          </div>
        </fieldset>
        <details class="advanced">
          <summary>Advanced</summary>
          <label>
            Attempts per request
            <input
              type="number"
              min="1"
              max="5"
              value={s().max_attempts}
              onInput={(e) => props.onChange("max_attempts", Number(e.currentTarget.value))}
            />
            <span class="hint">
              Active mode only: the first try plus fallbacks (fallback_to) and the retry with the original model. 1
              turns both off.
            </span>
          </label>
          <label>
            Largest request accepted (MiB)
            <input
              type="number"
              min="1"
              max="1024"
              value={s().max_request_mb}
              onInput={(e) => props.onChange("max_request_mb", Number(e.currentTarget.value))}
            />
            <span class="hint">Bigger requests are refused with 413. Long sessions with images can exceed the default 64.</span>
          </label>
        </details>
        <div class="actions">
          <button type="submit" disabled={props.busy}>Save</button>
          <span class="hint">A running proxy is restarted to apply these settings.</span>
        </div>
      </form>
    </section>
  );
}

/** Applied right away (it is a macOS login item, not an app setting). */
function LoginItem() {
  const [enabled, { mutate }] = createResource(() => commands.getLoginItem().catch(() => false));
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  return (
    <label class="check">
      <input
        type="checkbox"
        checked={enabled() ?? false}
        disabled={busy() || enabled.loading}
        onChange={async (e) => {
          const want = e.currentTarget.checked;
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
      <span>
        Open KrinoLM at login, in the menu bar
        <span class="hint block">
          Registers the copy of the app that is running now: install it in Applications first.
        </span>
        <Show when={error()}>
          <span class="error block">{error()}</span>
        </Show>
      </span>
    </label>
  );
}
