import { createEffect, createSignal, For, on, onCleanup, onMount, Show } from "solid-js";
import {
  commands,
  type ConfigCheck_Serialize as ConfigCheck,
  type ConfigPreview_Serialize as ConfigPreview,
  type CostRange,
} from "./bindings";
import YamlEditor, { type EditorHandle } from "./YamlEditor";
import RuleForm from "./RuleForm";
import GitPanel from "./GitPanel";
import type { GitSource_Serialize as GitSource } from "./bindings";
import { shortModel, time, usd } from "./format";

const RANGES: { value: CostRange; label: string }[] = [
  { value: "day", label: "24 hours" },
  { value: "week", label: "7 days" },
  { value: "month", label: "30 days" },
  { value: "all", label: "All" },
];

type Props = {
  /** Bumped when the backend reports a config change (file edited elsewhere). */
  externalVersion: number;
  onNotice: (ok: boolean, text: string) => void;
  git: GitSource | null;
  onOpenSettings: () => void;
};

export default function Rules(props: Props) {
  const [path, setPath] = createSignal("");
  const [original, setOriginal] = createSignal<string | null>(null);
  const [text, setText] = createSignal("");
  const [check, setCheck] = createSignal<ConfigCheck | null>(null);
  const [preview, setPreview] = createSignal<ConfigPreview | null>(null);
  const [previewError, setPreviewError] = createSignal<string | null>(null);
  const [previewing, setPreviewing] = createSignal(false);
  const [range, setRange] = createSignal<CostRange>("week");
  const [saving, setSaving] = createSignal(false);
  const [changedOnDisk, setChangedOnDisk] = createSignal(false);
  const [view, setView] = createSignal<"form" | "yaml">(
    (() => {
      try {
        return localStorage.getItem("rules-view") === "yaml" ? "yaml" : "form";
      } catch {
        return "form";
      }
    })(),
  );
  const chooseView = (v: "form" | "yaml") => {
    setView(v);
    try {
      localStorage.setItem("rules-view", v);
    } catch {
      /* storage unavailable */
    }
  };
  /** A change made by the form: the YAML editor follows it. */
  const fromForm = (t: string) => {
    setText(t);
    editor?.setText(t);
  };
  let editor: EditorHandle | undefined;

  const dirty = () => original() !== null && text() !== original();

  const load = async () => {
    const f = await commands.readConfig();
    setPath(f.path);
    setOriginal(f.content);
    setText(f.content);
    editor?.setText(f.content);
    setChangedOnDisk(false);
  };

  onMount(() => {
    load().catch((e) => props.onNotice(false, String(e)));
  });

  // Validate while typing.
  let checkTimer: number | undefined;
  createEffect(
    on(text, (t) => {
      window.clearTimeout(checkTimer);
      checkTimer = window.setTimeout(async () => {
        const c = await commands.checkConfig(t);
        setCheck(c);
        editor?.setProblem(c.ok ? null : { line: c.line, message: c.message ?? "invalid config" });
      }, 250);
    }),
  );

  // Preview (replay) when the text is valid, a bit after typing stops.
  let previewTimer: number | undefined;
  let previewSeq = 0;
  createEffect(
    on([check, range], ([c]) => {
      window.clearTimeout(previewTimer);
      if (!c?.ok) return;
      previewTimer = window.setTimeout(async () => {
        const seq = ++previewSeq;
        setPreviewing(true);
        try {
          const p = await commands.previewConfig(text(), range());
          if (seq === previewSeq) {
            setPreview(p);
            setPreviewError(null);
          }
        } catch (e) {
          if (seq === previewSeq) setPreviewError(String(e));
        } finally {
          if (seq === previewSeq) setPreviewing(false);
        }
      }, 900);
    }),
  );
  onCleanup(() => {
    window.clearTimeout(checkTimer);
    window.clearTimeout(previewTimer);
  });

  // The file changed elsewhere: follow it, unless there are unsaved edits.
  createEffect(
    on(
      () => props.externalVersion,
      async () => {
        const f = await commands.readConfig();
        if (f.content === original()) return;
        if (dirty()) setChangedOnDisk(true);
        else load();
      },
      { defer: true },
    ),
  );

  const save = async () => {
    setSaving(true);
    try {
      const n = await commands.saveConfig(text());
      if (n.ok) {
        setOriginal(text());
        setChangedOnDisk(false);
      }
    } catch (e) {
      props.onNotice(false, String(e));
    } finally {
      setSaving(false);
    }
  };

  const revert = () => {
    const o = original();
    if (o === null) return;
    setText(o);
    editor?.setText(o);
  };

  return (
    <>
      <section class="card">
        <div class="row-between">
          <div>
            <h2>Rules</h2>
            <span class="muted small mono">{path()}</span>
            <Show when={dirty()}>
              <span class="tag warn">unsaved</span>
            </Show>
          </div>
          <div class="actions inline">
            <div class="segmented" role="radiogroup" aria-label="Editor">
              <button role="radio" aria-checked={view() === "form"} class={view() === "form" ? "active" : ""} onClick={() => chooseView("form")}>
                Form
              </button>
              <button role="radio" aria-checked={view() === "yaml"} class={view() === "yaml" ? "active" : ""} onClick={() => chooseView("yaml")}>
                YAML
              </button>
            </div>
            <button class="secondary small" disabled={!dirty() || saving()} onClick={revert}>
              Revert
            </button>
            <button class="small" disabled={!dirty() || !check()?.ok || saving()} onClick={save}>
              Save and apply
            </button>
          </div>
        </div>
        <GitPanel
          git={props.git}
          text={text()}
          dirty={dirty()}
          onLoad={fromForm}
          onNotice={props.onNotice}
          onOpenSettings={props.onOpenSettings}
        />
        <Show when={changedOnDisk()}>
          <p class="notice error">
            The file changed on disk while you were editing. Saving will overwrite it;{" "}
            <a href="#" onClick={(e) => (e.preventDefault(), load())}>
              load the new version
            </a>{" "}
            to discard your edits.
          </p>
        </Show>
        <Show when={original() !== null} fallback={<p class="muted">Loading…</p>}>
          {/* The YAML editor stays mounted (undo history) and follows form edits. */}
          <div style={{ display: view() === "yaml" ? "block" : "none" }}>
            <YamlEditor initial={original()!} onChange={setText} ref={(h) => (editor = h)} />
          </div>
          <Show when={view() === "form"}>
            <RuleForm text={text()} onChange={fromForm} onError={(m) => props.onNotice(false, m)} />
          </Show>
        </Show>
        <div class="check-line">
          <Show when={check()}>
            {(c) => (
              <Show
                when={c().ok}
                fallback={
                  <span class="error">
                    ✗ {c().message}
                    {c().line != null ? ` (line ${c().line})` : ""}
                  </span>
                }
              >
                <span class="ok">✓ Valid · profiles: {c().profiles.join(", ")}</span>
              </Show>
            )}
          </Show>
        </div>
        <Show when={(check()?.warnings.length ?? 0) > 0}>
          <ul class="warnings">
            <For each={check()!.warnings}>{(w) => <li>⚠ {w}</li>}</For>
          </ul>
        </Show>
      </section>

      <section class="card">
        <div class="row-between">
          <h2>Preview on past requests {previewing() ? <span class="muted small">· updating…</span> : null}</h2>
          <div class="segmented" role="radiogroup" aria-label="Preview range">
            <For each={RANGES}>
              {(r) => (
                <button
                  role="radio"
                  aria-checked={range() === r.value}
                  class={range() === r.value ? "active" : ""}
                  onClick={() => setRange(r.value)}
                >
                  {r.label}
                </button>
              )}
            </For>
          </div>
        </div>
        <Show when={previewError()}>
          <p class="error">{previewError()}</p>
        </Show>
        <Show
          when={preview()}
          fallback={<p class="muted">The preview replays logged requests with the config in the editor.</p>}
        >
          {(p) => (
            <>
              <section class="stats inner">
                <div class="stat">
                  <span class="label">Requests replayed</span>
                  <span class="value">{p().requests}</span>
                </div>
                <div class="stat">
                  <span class="label">Decisions changed by your edit</span>
                  <span class="value">{p().changed_vs_current}</span>
                </div>
                <div class="stat">
                  <span class="label">Cost: actual · on disk · edited</span>
                  <span class="value small-value">
                    {usd(p().actual_cost_usd)} · {usd(p().current_cost_usd)} · <strong>{usd(p().edited_cost_usd)}</strong>
                  </span>
                  <span class="sub">{p().priced_requests} priced requests, cache rebuilds included</span>
                </div>
                <div class="stat">
                  <span class="label">Model switches inside sessions</span>
                  <span class="value">{p().session_switches}</span>
                </div>
              </section>

              <Show when={p().missing_user_text > 0}>
                <p class="notice info">
                  {p().missing_user_text} requests have no logged prompt text, so <code>last_user_message</code> rules
                  could not match them. Turn on "Log prompt text" in Settings to preview keyword rules.
                </p>
              </Show>
              <Show when={p().system_rules_unevaluable > 0}>
                <p class="notice info">
                  <code>system_prompt</code> rules cannot be previewed: the system prompt is never logged.
                </p>
              </Show>

              <div class="grid-2">
                <div>
                  <h3>By rule</h3>
                  <table>
                    <tbody>
                      <For each={p().by_rule}>
                        {(r) => (
                          <tr>
                            <td>{r.key}</td>
                            <td class="num">{r.count}</td>
                          </tr>
                        )}
                      </For>
                    </tbody>
                  </table>
                </div>
                <div>
                  <h3>Actually served → with this config</h3>
                  <table>
                    <tbody>
                      <For each={p().routes}>
                        {(r) => (
                          <tr>
                            <td>
                              {shortModel(r.actual)} → <strong>{shortModel(r.decided)}</strong>
                            </td>
                            <td class="num">{r.count}</td>
                          </tr>
                        )}
                      </For>
                    </tbody>
                  </table>
                </div>
              </div>

              <Show when={p().changes.length > 0}>
                <h3>Changed decisions</h3>
                <div class="table-wrap short">
                  <table>
                    <thead>
                      <tr>
                        <th>Time</th>
                        <th>Requested</th>
                        <th>On disk</th>
                        <th>Edited</th>
                        <th>Rule</th>
                      </tr>
                    </thead>
                    <tbody>
                      <For each={p().changes}>
                        {(c) => (
                          <tr>
                            <td class="mono">{time(c.ts_ms)}</td>
                            <td>{shortModel(c.requested)}</td>
                            <td>{shortModel(c.current)}</td>
                            <td>
                              <strong>{shortModel(c.edited)}</strong>
                            </td>
                            <td class="muted">{c.rule}</td>
                          </tr>
                        )}
                      </For>
                    </tbody>
                  </table>
                </div>
              </Show>
            </>
          )}
        </Show>
      </section>
    </>
  );
}
