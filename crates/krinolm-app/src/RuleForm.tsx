import { createEffect, createMemo, createSignal, For, Index, Show } from "solid-js";
import type { Document } from "yaml";
import ModelsForm from "./ModelsForm";
import BudgetsForm from "./BudgetsForm";
import {
  addEntry,
  addRule,
  CONDITIONS,
  type Condition,
  type ConfigView,
  EFFORTS,
  edit,
  freshName,
  move,
  parse,
  type Path,
  POLICIES,
  type Range,
  removeAt,
  removeEntry,
  renameProfile,
  renameTier,
  type Rule,
  setBound,
  setValue,
  tierUsers,
} from "./configDoc";

type Props = {
  text: string;
  onChange: (text: string) => void;
  onError: (message: string) => void;
};

const NAME_RE = /^[A-Za-z0-9_.-]+$/;

/** Form view of router.yaml: profiles, rules, tiers and session settings. */
export default function RuleForm(props: Props) {
  const parsed = createMemo(() => parse(props.text));
  const view = () => {
    const p = parsed();
    return p.ok ? p.view : null;
  };

  const apply = (fn: (doc: Document) => void) => {
    try {
      props.onChange(edit(props.text, fn));
    } catch (e) {
      props.onError(String(e));
    }
  };

  const profileNames = () => Object.keys(view()?.profiles ?? {});
  const tierNames = () => Object.keys(view()?.tiers ?? {});
  const modelNames = () => Object.keys(view()?.models ?? {});

  const [selected, setSelected] = createSignal<string>("");
  const [section, setSection] = createSignal<"routing" | "models" | "budgets">("routing");
  // Keep a valid selection when profiles are added, renamed or removed.
  createEffect(() => {
    const names = profileNames();
    if (names.length && !names.includes(selected())) {
      setSelected(view()?.default_profile && names.includes(view()!.default_profile!) ? view()!.default_profile! : names[0]);
    }
  });

  const addProfile = () => {
    const name = freshName("nuovo-profilo", profileNames());
    apply((d) => addEntry(d, "profiles", name, { client_model_policy: "downgrade_only", default_tier: tierNames()[0] ?? "" }));
    setSelected(name);
  };

  const rename = (kind: "profile" | "tier", from: string, to: string) => {
    to = to.trim();
    if (to === from) return;
    const taken = kind === "profile" ? profileNames() : tierNames();
    if (!NAME_RE.test(to)) return props.onError(`"${to}" is not a valid name: use letters, digits, - _ .`);
    if (taken.includes(to)) return props.onError(`A ${kind} called "${to}" already exists.`);
    apply((d) => (kind === "profile" ? renameProfile(d, from, to) : renameTier(d, from, to)));
    if (kind === "profile" && selected() === from) setSelected(to);
  };

  return (
    <Show
      when={parsed().ok}
      fallback={
        <div class="form-blocked">
          <p class="error">
            The YAML has a syntax error
            {(() => {
              const p = parsed();
              return !p.ok && p.line != null ? ` at line ${p.line}` : "";
            })()}
            : {(() => {
              const p = parsed();
              return p.ok ? "" : p.message;
            })()}
          </p>
          <p class="muted">Fix it in the YAML view, then come back to the form.</p>
        </div>
      }
    >
      <div class="rule-form">
        <div class="subnav">
          <button class={section() === "routing" ? "active" : ""} onClick={() => setSection("routing")}>
            Routing
          </button>
          <button class={section() === "models" ? "active" : ""} onClick={() => setSection("models")}>
            Models & prices
          </button>
          <button class={section() === "budgets" ? "active" : ""} onClick={() => setSection("budgets")}>
            Budgets
          </button>
        </div>
        <Show when={section() === "budgets"}>
          <BudgetsForm view={view()!} apply={apply} />
        </Show>
        <Show when={section() === "models"}>
          <ModelsForm view={view()!} apply={apply} onError={props.onError} />
        </Show>
        <Show when={section() === "routing"}>
        {/* ---- general ---- */}
        <div class="form-row">
          <label class="field">
            <span>Default profile</span>
            <select
              value={view()?.default_profile ?? ""}
              onChange={(e) => apply((d) => setValue(d, ["default_profile"], e.currentTarget.value))}
            >
              <For each={profileNames()}>{(n) => <option value={n}>{n}</option>}</For>
            </select>
            <small>Used when the client asks for a concrete model.</small>
          </label>
          <label class="field">
            <span>Session memory (minutes)</span>
            <input
              type="number"
              min="1"
              value={view()?.session?.ttl_minutes ?? 120}
              onChange={(e) => apply((d) => setValue(d, ["session", "ttl_minutes"], num(e.currentTarget.value)))}
            />
            <small>A conversation idle this long starts over.</small>
          </label>
        </div>

        {/* ---- profiles ---- */}
        <h3>Profiles</h3>
        <div class="profile-tabs">
          <For each={profileNames()}>
            {(n) => (
              <button class={`chip ${selected() === n ? "active" : ""}`} onClick={() => setSelected(n)}>
                {n}
                <Show when={view()?.default_profile === n}>
                  <span class="tag shadow">default</span>
                </Show>
              </button>
            )}
          </For>
          <button class="chip add" onClick={addProfile}>
            + Profile
          </button>
        </div>

        <Show when={view()?.profiles[selected()] !== undefined}>
          <ProfileEditor
            name={selected()}
            view={view()!}
            tiers={tierNames()}
            apply={apply}
            onRename={(to) => rename("profile", selected(), to)}
            onDelete={() => {
              const name = selected();
              if (view()?.default_profile === name)
                return props.onError("This is the default profile: pick another default first.");
              apply((d) => removeEntry(d, "profiles", name));
            }}
          />
        </Show>

        {/* ---- tiers ---- */}
        <h3>Tiers</h3>
        <p class="muted small">A tier is a model plus, optionally, an effort level. Rules and profiles point at tiers.</p>
        <table class="tiers">
          <thead>
            <tr>
              <th>Name</th>
              <th>Model</th>
              <th>Effort</th>
              <th />
            </tr>
          </thead>
          <tbody>
            <Index each={tierNames()}>
              {(name) => {
                const tier = () => view()?.tiers[name()] ?? {};
                return (
                  <tr>
                    <td>
                      <input class="name" value={name()} onChange={(e) => rename("tier", name(), e.currentTarget.value)} />
                    </td>
                    <td>
                      <select
                        value={tier().model ?? ""}
                        onChange={(e) => apply((d) => setValue(d, ["tiers", name(), "model"], e.currentTarget.value))}
                      >
                        <Show when={tier().model && !modelNames().includes(tier().model!)}>
                          <option value={tier().model}>{tier().model} (not in models)</option>
                        </Show>
                        <For each={modelNames()}>{(m) => <option value={m}>{m}</option>}</For>
                      </select>
                    </td>
                    <td>
                      <select
                        value={tier().effort ?? ""}
                        onChange={(e) =>
                          apply((d) => setValue(d, ["tiers", name(), "effort"], e.currentTarget.value || undefined))
                        }
                      >
                        <option value="">client's choice</option>
                        <For each={EFFORTS}>{(x) => <option value={x}>{x}</option>}</For>
                      </select>
                    </td>
                    <td class="num">
                      <button
                        class="icon"
                        title="Delete tier"
                        onClick={() => {
                          const users = tierUsers(view()!, name());
                          if (users.length)
                            return props.onError(`Tier "${name()}" is still used by: ${users.join(", ")}.`);
                          apply((d) => removeEntry(d, "tiers", name()));
                        }}
                      >
                        ✕
                      </button>
                    </td>
                  </tr>
                );
              }}
            </Index>
          </tbody>
        </table>
        <button
          class="secondary small"
          onClick={() =>
            apply((d) =>
              addEntry(d, "tiers", freshName("nuovo-tier", tierNames()), { model: modelNames()[0] ?? "" }, true),
            )
          }
        >
          + Tier
        </button>
        </Show>
      </div>
    </Show>
  );
}

function ProfileEditor(props: {
  name: string;
  view: ConfigView;
  tiers: string[];
  apply: (fn: (d: Document) => void) => void;
  onRename: (to: string) => void;
  onDelete: () => void;
}) {
  const p = () => props.view.profiles[props.name] ?? {};
  const base = (): Path => ["profiles", props.name];
  const rules = () => p().rules ?? [];
  const policy = () => p().client_model_policy ?? "downgrade_only";

  return (
    <div class="profile">
      <div class="form-row">
        <label class="field">
          <span>Name</span>
          <input class="name" value={props.name} onChange={(e) => props.onRename(e.currentTarget.value)} />
        </label>
        <label class="field">
          <span>Client model</span>
          <select
            value={policy()}
            onChange={(e) => props.apply((d) => setValue(d, [...base(), "client_model_policy"], e.currentTarget.value))}
          >
            <For each={POLICIES}>{(x) => <option value={x.value}>{x.label}</option>}</For>
          </select>
          <small>{POLICIES.find((x) => x.value === policy())?.hint}</small>
        </label>
        <label class="field">
          <span>Default tier</span>
          <TierSelect
            value={p().default_tier}
            tiers={props.tiers}
            onChange={(v) => props.apply((d) => setValue(d, [...base(), "default_tier"], v))}
          />
          <small>When no rule matches.</small>
        </label>
      </div>
      <div class="form-row checks">
        <label class="check">
          <input
            type="checkbox"
            checked={p().sticky ?? true}
            onChange={(e) => props.apply((d) => setValue(d, [...base(), "sticky"], e.currentTarget.checked))}
          />
          <span>
            Sticky sessions <small>one model per conversation, protects the prompt cache</small>
          </span>
        </label>
        <label class="check">
          <input
            type="checkbox"
            checked={p().allow_escalation ?? true}
            disabled={!(p().sticky ?? true)}
            onChange={(e) => props.apply((d) => setValue(d, [...base(), "allow_escalation"], e.currentTarget.checked))}
          />
          <span>
            Allow escalation <small>a rule on a later turn may move the session to a bigger model</small>
          </span>
        </label>
      </div>
      <Show when={policy() === "honor"}>
        <p class="notice info">With "Honor" the client's model is kept: rules and the default tier only apply to "router/{props.name}".</p>
      </Show>

      <div class="row-between">
        <h4>Rules · first match wins</h4>
        <button class="secondary small danger-text" onClick={props.onDelete}>
          Delete profile
        </button>
      </div>
      <Show when={rules().length === 0}>
        <p class="muted small">No rules: every new conversation goes to the default tier.</p>
      </Show>
      <ol class="rules">
        <Index each={rules()}>
          {(rule, i) => (
            <RuleCard
              rule={rule()}
              index={i}
              count={rules().length}
              path={[...base(), "rules", i]}
              tiers={props.tiers}
              apply={props.apply}
              onMove={(to) => props.apply((d) => move(d, [...base(), "rules"], i, to))}
              onDelete={() => props.apply((d) => removeAt(d, [...base(), "rules"], i))}
            />
          )}
        </Index>
      </ol>
      <button
        class="secondary small"
        onClick={() =>
          props.apply((d) =>
            addRule(d, props.name, {
              name: freshName(
                "nuova-regola",
                rules().map((r) => r.name),
              ),
              when: { context_tokens: { min: 100000 } },
              tier: props.tiers[0] ?? "",
            }),
          )
        }
      >
        + Rule
      </button>
    </div>
  );
}

function RuleCard(props: {
  rule: Rule;
  index: number;
  count: number;
  path: Path;
  tiers: string[];
  apply: (fn: (d: Document) => void) => void;
  onMove: (to: number) => void;
  onDelete: () => void;
}) {
  const when = (): Condition => (props.rule?.when ?? {}) as Condition;
  const present = () => CONDITIONS.filter((c) => when()[c.key] !== undefined);
  const missing = () => CONDITIONS.filter((c) => when()[c.key] === undefined);
  const wpath = (): Path => [...props.path, "when"];

  const addCondition = (key: string) => {
    const c = CONDITIONS.find((x) => x.key === key);
    if (!c) return;
    const value = c.kind === "range" ? { min: 0 } : c.kind === "bool" ? true : "";
    props.apply((d) => {
      if (!d.hasIn(wpath())) {
        const node = d.createNode({ [key]: value }) as { flow?: boolean };
        node.flow = true;
        d.setIn(wpath(), node);
      } else if (c.kind === "range") setBound(d, [...wpath(), key], "min", 0);
      else d.setIn([...wpath(), key], d.createNode(value));
    });
  };

  return (
    <li class="rule">
      <div class="rule-head">
        <span class="rule-index">{props.index + 1}</span>
        <input
          class="name"
          value={props.rule?.name ?? ""}
          onChange={(e) => props.apply((d) => setValue(d, [...props.path, "name"], e.currentTarget.value.trim()))}
        />
        <span class="muted">→</span>
        <TierSelect
          value={props.rule?.tier}
          tiers={props.tiers}
          onChange={(v) => props.apply((d) => setValue(d, [...props.path, "tier"], v))}
        />
        <span class="spacer" />
        <button class="icon" title="Move up" disabled={props.index === 0} onClick={() => props.onMove(props.index - 1)}>
          ↑
        </button>
        <button
          class="icon"
          title="Move down"
          disabled={props.index === props.count - 1}
          onClick={() => props.onMove(props.index + 1)}
        >
          ↓
        </button>
        <button class="icon" title="Delete rule" onClick={props.onDelete}>
          ✕
        </button>
      </div>
      <div class="conditions">
        <Show when={present().length === 0}>
          <p class="warn small">No conditions: this rule matches everything, rules below it never run.</p>
        </Show>
        <For each={present()}>
          {(c) => (
            <div class="condition" title={c.hint}>
              <span class="cond-label">{c.label}</span>
              <Show when={c.kind === "range"}>
                <RangeInputs
                  value={when()[c.key] as Range}
                  onChange={(bound, v) => props.apply((d) => setBound(d, [...wpath(), c.key], bound, v))}
                />
              </Show>
              <Show when={c.kind === "bool"}>
                <select
                  value={String(when()[c.key])}
                  onChange={(e) => props.apply((d) => setValue(d, [...wpath(), c.key], e.currentTarget.value === "true"))}
                >
                  <option value="true">yes</option>
                  <option value="false">no</option>
                </select>
              </Show>
              <Show when={c.kind === "regex"}>
                <input
                  class="regex"
                  value={String(when()[c.key] ?? "")}
                  placeholder="regex, case-insensitive"
                  onChange={(e) => props.apply((d) => d.setIn([...wpath(), c.key], d.createNode(e.currentTarget.value)))}
                />
              </Show>
              <button
                class="icon"
                title="Remove condition"
                onClick={() => props.apply((d) => setValue(d, [...wpath(), c.key], undefined))}
              >
                ✕
              </button>
            </div>
          )}
        </For>
        <Show when={missing().length > 0}>
          <select
            class="add-condition"
            value=""
            onChange={(e) => {
              addCondition(e.currentTarget.value);
              e.currentTarget.value = "";
            }}
          >
            <option value="">+ condition…</option>
            <For each={missing()}>{(c) => <option value={c.key}>{c.label}</option>}</For>
          </select>
        </Show>
      </div>
    </li>
  );
}

function RangeInputs(props: { value: Range; onChange: (bound: "min" | "max", v: number | undefined) => void }) {
  return (
    <span class="range">
      <input
        type="number"
        min="0"
        placeholder="min"
        value={props.value?.min ?? ""}
        onChange={(e) => props.onChange("min", num(e.currentTarget.value))}
      />
      <span class="muted">–</span>
      <input
        type="number"
        min="0"
        placeholder="max"
        value={props.value?.max ?? ""}
        onChange={(e) => props.onChange("max", num(e.currentTarget.value))}
      />
    </span>
  );
}

function TierSelect(props: { value: string | undefined; tiers: string[]; onChange: (v: string) => void }) {
  return (
    <select value={props.value ?? ""} onChange={(e) => props.onChange(e.currentTarget.value)}>
      <Show when={props.value && !props.tiers.includes(props.value)}>
        <option value={props.value}>{props.value} (missing)</option>
      </Show>
      <For each={props.tiers}>{(t) => <option value={t}>{t}</option>}</For>
    </select>
  );
}

function num(s: string): number | undefined {
  if (s.trim() === "") return undefined;
  const n = Number(s);
  return Number.isFinite(n) && n >= 0 ? Math.floor(n) : undefined;
}
