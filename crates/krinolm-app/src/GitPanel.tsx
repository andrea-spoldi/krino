import { createMemo, createSignal, For, Show } from "solid-js";
import {
  commands,
  type GitCommit,
  type GitSource_Serialize as GitSource,
  type Imported_Serialize as Imported,
} from "./bindings";
import { lineDiff } from "./lineDiff";

type Props = {
  git: GitSource | null;
  /** Text in the editor (import compares against it). */
  text: string;
  /** Unsaved edits: export would not include them. */
  dirty: boolean;
  onLoad: (content: string) => void;
  onNotice: (ok: boolean, text: string) => void;
  onOpenSettings: () => void;
};

const DEFAULT_MESSAGE = "Update router.yaml from KrinoLM";

function shortSha(c: GitCommit) {
  return c.sha.slice(0, 7);
}

function when(c: GitCommit) {
  return new Date((c.time ?? 0) * 1000).toLocaleString();
}

/** Import router.yaml from Git into the editor, or export the saved file. */
export default function GitPanel(props: Props) {
  const [mode, setMode] = createSignal<"idle" | "import" | "export">("idle");
  const [busy, setBusy] = createSignal(false);
  const [imported, setImported] = createSignal<Imported | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const [message, setMessage] = createSignal(DEFAULT_MESSAGE);

  const configured = () => !!props.git && props.git.url.trim() !== "";
  const where = () => (props.git ? `${props.git.url} · ${props.git.branch} · ${props.git.path}` : "");

  const diff = createMemo(() => {
    const c = imported()?.content;
    return c == null ? null : lineDiff(props.text, c);
  });

  const doImport = async () => {
    setMode("import");
    setBusy(true);
    setError(null);
    setImported(null);
    try {
      setImported(await commands.gitImport());
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const doExport = async () => {
    setBusy(true);
    setError(null);
    try {
      const r = await commands.gitExport(message());
      props.onNotice(true, r.message);
      setMode("idle");
      setMessage(DEFAULT_MESSAGE);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div class="git-panel">
      <div class="git-bar">
        <span class="git-label">Git</span>
        <Show
          when={configured()}
          fallback={
            <span class="muted small">
              Keep the rules in a Git repository to share them or back them up.{" "}
              <a href="#" onClick={(e) => (e.preventDefault(), props.onOpenSettings())}>
                Set one in Settings
              </a>
            </span>
          }
        >
          <span class="muted small mono git-where" title={where()}>
            {where()}
          </span>
          <button class="secondary small" disabled={busy()} onClick={doImport}>
            Import…
          </button>
          <button
            class="secondary small"
            disabled={busy() || props.dirty}
            title={props.dirty ? "Save your changes first: export sends the saved file" : ""}
            onClick={() => {
              setError(null);
              setMode(mode() === "export" ? "idle" : "export");
            }}
          >
            Export…
          </button>
        </Show>
      </div>

      <Show when={mode() === "import"}>
        <div class="git-box">
          <Show when={busy()}>
            <p class="muted small">Fetching {props.git?.path}…</p>
          </Show>
          <Show when={error()}>
            <p class="error small pre">{error()}</p>
          </Show>
          <Show when={imported()}>
            {(imp) => (
              <>
                <p class="small">
                  <span class="mono">{shortSha(imp().commit)}</span> “{imp().commit.subject}” ·{" "}
                  {imp().commit.author} · {when(imp().commit)}
                </p>
                <Show
                  when={imp().content != null}
                  fallback={
                    <p class="muted small">
                      {props.git?.path} is not in the repository yet: export it to create it.
                    </p>
                  }
                >
                  <Show
                    when={(diff()?.hunks.length ?? 0) > 0}
                    fallback={<p class="ok small">Same as the editor: nothing to import.</p>}
                  >
                    <p class="small">
                      Compared with the editor: <span class="diff-add">+{diff()!.added}</span>{" "}
                      <span class="diff-del">−{diff()!.removed}</span> lines
                    </p>
                    <div class="diff">
                      <For each={diff()!.hunks}>
                        {(h, k) => (
                          <>
                            <Show when={k() > 0}>
                              <div class="diff-gap">⋯</div>
                            </Show>
                            <For each={h.lines}>
                              {(l) => (
                                <div class={`diff-line ${l.kind}`}>
                                  <span class="diff-no">{l.kind === "add" ? "" : l.oldNo}</span>
                                  <span class="diff-no">{l.kind === "del" ? "" : l.newNo}</span>
                                  <span class="diff-sign">{l.kind === "add" ? "+" : l.kind === "del" ? "−" : " "}</span>
                                  <span class="diff-text">{l.text}</span>
                                </div>
                              )}
                            </For>
                          </>
                        )}
                      </For>
                    </div>
                    <p class="muted small">
                      Loading puts this text in the editor: it is validated and previewed as usual, and applied only
                      when you save.{props.dirty ? " Your unsaved edits will be replaced." : ""}
                    </p>
                  </Show>
                </Show>
                <div class="actions inline">
                  <Show when={imp().content != null && (diff()?.hunks.length ?? 0) > 0}>
                    <button
                      class="small"
                      onClick={() => {
                        props.onLoad(imp().content!);
                        setMode("idle");
                        props.onNotice(true, `Loaded ${props.git?.path} at ${shortSha(imp().commit)}: review it and save.`);
                      }}
                    >
                      Load into editor
                    </button>
                  </Show>
                  <button class="secondary small" onClick={() => setMode("idle")}>
                    Close
                  </button>
                </div>
              </>
            )}
          </Show>
        </div>
      </Show>

      <Show when={mode() === "export"}>
        <div class="git-box">
          <p class="small">
            Commits the saved router.yaml as <span class="mono">{props.git?.path}</span> and pushes it to{" "}
            <span class="mono">{props.git?.branch}</span>, using your git and its credentials.
          </p>
          <label class="field-inline">
            Commit message
            <input value={message()} onInput={(e) => setMessage(e.currentTarget.value)} />
          </label>
          <Show when={error()}>
            <p class="error small pre">{error()}</p>
          </Show>
          <div class="actions inline">
            <button class="small" disabled={busy() || message().trim() === ""} onClick={doExport}>
              {busy() ? "Pushing…" : "Commit and push"}
            </button>
            <button class="secondary small" disabled={busy()} onClick={() => setMode("idle")}>
              Cancel
            </button>
          </div>
        </div>
      </Show>
    </div>
  );
}
