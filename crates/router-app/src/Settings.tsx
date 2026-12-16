import type { AppMode, AppSettings_Serialize as AppSettings, TerminalKind } from "./bindings";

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
        <div class="actions">
          <button type="submit" disabled={props.busy}>Save</button>
          <span class="hint">A running proxy is restarted to apply mode, address and paths.</span>
        </div>
      </form>
    </section>
  );
}
