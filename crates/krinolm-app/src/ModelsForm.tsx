import { createResource, For, Index, Show } from "solid-js";
import type { Document } from "yaml";
import { type BundledPrice_Serialize as BundledPrice, commands } from "./bindings";
import {
  addEntry,
  type ConfigView,
  freshName,
  modelUsers,
  type ModelSpec,
  type Path,
  PRICE_FIELDS,
  removeEntry,
  renameModel,
  setList,
  setPrice,
  setValue,
  THINKING_MODES,
} from "./configDoc";

type Props = {
  view: ConfigView;
  apply: (fn: (d: Document) => void) => void;
  onError: (message: string) => void;
};

const NAME_RE = /^[A-Za-z0-9_.:/-]+$/;

/** Longest bundled prefix matching a model name. */
function bundledFor(list: BundledPrice[] | undefined, model: string): BundledPrice | undefined {
  return (list ?? [])
    .filter((p) => model.startsWith(p.prefix))
    .sort((a, b) => b.prefix.length - a.prefix.length)[0];
}

export default function ModelsForm(props: Props) {
  const [bundled] = createResource(() => commands.bundledPrices().catch(() => [] as BundledPrice[]));
  const names = () => Object.keys(props.view.models);
  const families = () => Object.entries(props.view.families ?? {});

  const rename = (from: string, to: string) => {
    to = to.trim();
    if (to === from) return;
    if (!NAME_RE.test(to)) return props.onError(`"${to}" is not a valid model name.`);
    if (names().includes(to)) return props.onError(`A model called "${to}" already exists.`);
    props.apply((d) => renameModel(d, from, to));
  };

  const addModel = () =>
    props.apply((d) =>
      addEntry(d, "models", freshName("claude-new-model", names()), {
        rank: 2,
        context_window: 1000000,
        max_output: 128000,
        thinking: true,
        thinking_modes: ["adaptive"],
        forced_tool_choice: false,
        sampling_params: false,
      }),
    );

  return (
    <div class="models-form">
      <p class="muted small">
        The models the router may pick, what each accepts, and what it costs. Prices are USD per million tokens;
        cache write is the 5-minute rate. A model without a price here uses the bundled price list. Models served by
        another provider (Amazon Bedrock) are marked "via"; providers are set in the YAML view.
      </p>

      <Index each={names()}>
        {(name) => (
          <ModelCard
            name={name()}
            spec={props.view.models[name()] ?? {}}
            all={names()}
            users={modelUsers(props.view, name())}
            bundled={bundledFor(bundled(), name())}
            apply={props.apply}
            onRename={(to) => rename(name(), to)}
            onDelete={() => {
              const users = modelUsers(props.view, name());
              if (users.length) return props.onError(`"${name()}" is still used by: ${users.join(", ")}.`);
              props.apply((d) => removeEntry(d, "models", name()));
            }}
          />
        )}
      </Index>
      <button class="secondary small" onClick={addModel}>
        + Model
      </button>

      <h3>Model families</h3>
      <p class="muted small">
        Rank for requested models that are not in the list above (older versions, dated ids). Longest matching
        prefix wins.
      </p>
      <table class="tiers">
        <thead>
          <tr>
            <th>Prefix</th>
            <th>Rank</th>
            <th />
          </tr>
        </thead>
        <tbody>
          <Index each={families()}>
            {(entry) => (
              <tr>
                <td class="mono">{entry()[0]}</td>
                <td>
                  <RankSelect
                    value={entry()[1]}
                    onChange={(v) => props.apply((d) => setValue(d, ["families", entry()[0]], v))}
                  />
                </td>
                <td class="num">
                  <button
                    class="icon"
                    title="Remove family"
                    onClick={() => props.apply((d) => removeEntry(d, "families", entry()[0]))}
                  >
                    ✕
                  </button>
                </td>
              </tr>
            )}
          </Index>
        </tbody>
      </table>
      <form
        class="inline-add"
        onSubmit={(e) => {
          e.preventDefault();
          const input = e.currentTarget.elements.namedItem("prefix") as HTMLInputElement;
          const prefix = input.value.trim();
          if (!prefix) return;
          if (!NAME_RE.test(prefix)) return props.onError(`"${prefix}" is not a valid prefix.`);
          props.apply((d) => addEntry(d, "families", prefix, 2));
          input.value = "";
        }}
      >
        <input name="prefix" class="name" placeholder="claude-sonnet" />
        <button class="secondary small" type="submit">
          + Family
        </button>
      </form>
    </div>
  );
}

function ModelCard(props: {
  name: string;
  spec: ModelSpec;
  all: string[];
  users: string[];
  bundled: BundledPrice | undefined;
  apply: (fn: (d: Document) => void) => void;
  onRename: (to: string) => void;
  onDelete: () => void;
}) {
  const base = (): Path => ["models", props.name];
  const s = () => props.spec;
  const thinking = () => s().thinking ?? true;
  const modes = () => s().thinking_modes ?? ["adaptive", "enabled", "disabled"];
  const fallbacks = () => s().fallback_to ?? [];
  const price = () => s().price;
  const lc = () => price()?.long_context;

  const toggleMode = (mode: string, on: boolean) => {
    const next = THINKING_MODES.map((m) => m.value).filter((m) => (m === mode ? on : modes().includes(m)));
    props.apply((d) => setList(d, [...base(), "thinking_modes"], next));
  };

  const copyBundled = () => {
    const b = props.bundled;
    if (!b) return;
    props.apply((d) => {
      for (const f of PRICE_FIELDS) setPrice(d, props.name, f.key, b[f.key] ?? undefined);
      if (b.long_context)
        for (const k of ["above_tokens", ...PRICE_FIELDS.map((f) => f.key)] as const)
          setPrice(d, props.name, k, b.long_context[k] ?? undefined, true);
    });
  };

  return (
    <div class="profile model">
      <div class="rule-head">
        <input class="name model-name" value={props.name} onChange={(e) => props.onRename(e.currentTarget.value)} />
        <label class="inline-field">
          rank
          <RankSelect value={s().rank} onChange={(v) => props.apply((d) => setValue(d, [...base(), "rank"], v))} />
        </label>
        <Show when={props.spec.provider}>
          <span class="tag shadow" title={`Sent to provider '${props.spec.provider}' as ${props.spec.upstream_model}`}>
            via {props.spec.provider} · {props.spec.upstream_model}
          </span>
        </Show>
        <span class="muted small users">{props.users.length ? `used by ${props.users.join(", ")}` : "not used by any tier"}</span>
        <button class="icon" title="Delete model" onClick={props.onDelete}>
          ✕
        </button>
      </div>

      <div class="model-grid">
        <div>
          <h4>Limits</h4>
          <label class="inline-field">
            Context window
            <NumberInput
              value={s().context_window}
              onChange={(v) => props.apply((d) => setValue(d, [...base(), "context_window"], v))}
            />
          </label>
          <label class="inline-field">
            Max output
            <NumberInput
              value={s().max_output}
              onChange={(v) => props.apply((d) => setValue(d, [...base(), "max_output"], v))}
            />
          </label>
        </div>

        <div>
          <h4>Accepts</h4>
          <label class="check">
            <input
              type="checkbox"
              checked={thinking()}
              onChange={(e) => props.apply((d) => setValue(d, [...base(), "thinking"], e.currentTarget.checked))}
            />
            <span>Extended thinking</span>
          </label>
          <div class="mode-list" classList={{ disabled: !thinking() }}>
            <For each={THINKING_MODES}>
              {(m) => (
                <label class="check small" title={m.hint}>
                  <input
                    type="checkbox"
                    disabled={!thinking()}
                    checked={modes().includes(m.value)}
                    onChange={(e) => toggleMode(m.value, e.currentTarget.checked)}
                  />
                  <span class="mono">{m.value}</span>
                </label>
              )}
            </For>
          </div>
          <label class="check">
            <input
              type="checkbox"
              checked={s().forced_tool_choice ?? true}
              onChange={(e) =>
                props.apply((d) => setValue(d, [...base(), "forced_tool_choice"], e.currentTarget.checked))
              }
            />
            <span>
              Forced tool_choice <small>if off, such requests are never routed here</small>
            </span>
          </label>
          <label class="check">
            <input
              type="checkbox"
              checked={s().sampling_params ?? true}
              onChange={(e) => props.apply((d) => setValue(d, [...base(), "sampling_params"], e.currentTarget.checked))}
            />
            <span>
              Sampling parameters <small>if off, temperature/top_p/top_k are removed</small>
            </span>
          </label>
        </div>

        <div>
          <h4>Fallback on 429 / 5xx / 529</h4>
          <ol class="fallbacks">
            <For each={fallbacks()}>
              {(f, i) => (
                <li>
                  <span class="mono">{f}</span>
                  <Show when={!props.all.includes(f)}>
                    <span class="tag err">unknown</span>
                  </Show>
                  <button
                    class="icon"
                    title="Remove"
                    onClick={() =>
                      props.apply((d) =>
                        setList(
                          d,
                          [...base(), "fallback_to"],
                          fallbacks().filter((_, j) => j !== i()),
                        ),
                      )
                    }
                  >
                    ✕
                  </button>
                </li>
              )}
            </For>
          </ol>
          <Show when={fallbacks().length === 0}>
            <p class="muted small">None: errors go straight back to the client.</p>
          </Show>
          <Show when={props.all.some((m) => m !== props.name && !fallbacks().includes(m))}>
            <select
              class="add-condition"
              value=""
              onChange={(e) => {
                const v = e.currentTarget.value;
                e.currentTarget.value = "";
                if (v) props.apply((d) => setList(d, [...base(), "fallback_to"], [...fallbacks(), v]));
              }}
            >
              <option value="">+ fallback…</option>
              <For each={props.all.filter((m) => m !== props.name && !fallbacks().includes(m))}>
                {(m) => <option value={m}>{m}</option>}
              </For>
            </select>
          </Show>
        </div>
      </div>

      <h4>
        Price, USD / million tokens{" "}
        <Show
          when={price()}
          fallback={
            <Show when={props.bundled} fallback={<span class="tag err">no price: costs not estimated</span>}>
              <span class="tag shadow">bundled list ({props.bundled!.prefix})</span>
            </Show>
          }
        >
          <span class="tag ok">router.yaml</span>
        </Show>
      </h4>
      <div class="price-row">
        <For each={PRICE_FIELDS}>
          {(f) => (
            <label class="inline-field">
              {f.label}
              <NumberInput
                decimal
                value={price()?.[f.key]}
                placeholder={props.bundled ? String(props.bundled[f.key]) : ""}
                onChange={(v) => props.apply((d) => setPrice(d, props.name, f.key, v))}
              />
            </label>
          )}
        </For>
        <Show when={!price() && props.bundled}>
          <button class="secondary small" onClick={copyBundled}>
            Copy into router.yaml
          </button>
        </Show>
      </div>
      <label class="check">
        <input
          type="checkbox"
          checked={lc() !== undefined}
          disabled={!price()}
          onChange={(e) => {
            const on = e.currentTarget.checked;
            props.apply((d) => {
              if (!on) return setPrice(d, props.name, "long_context", undefined);
              // Start from the base rates; the user raises them.
              setPrice(d, props.name, "above_tokens", 200000, true);
              for (const f of PRICE_FIELDS) setPrice(d, props.name, f.key, price()?.[f.key] ?? 0, true);
            });
          }}
        />
        <span>
          Higher rates for long prompts <small>input + cache reads + cache writes above a threshold</small>
        </span>
      </label>
      <Show when={lc()}>
        <div class="price-row">
          <label class="inline-field">
            Above tokens
            <NumberInput
              value={lc()?.above_tokens}
              onChange={(v) => props.apply((d) => setPrice(d, props.name, "above_tokens", v, true))}
            />
          </label>
          <For each={PRICE_FIELDS}>
            {(f) => (
              <label class="inline-field">
                {f.label}
                <NumberInput
                  decimal
                  value={lc()?.[f.key]}
                  onChange={(v) => props.apply((d) => setPrice(d, props.name, f.key, v, true))}
                />
              </label>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}

function RankSelect(props: { value: number | undefined; onChange: (v: number) => void }) {
  return (
    <select value={String(props.value ?? "")} onChange={(e) => props.onChange(Number(e.currentTarget.value))}>
      <Show when={props.value === undefined}>
        <option value="">–</option>
      </Show>
      <For each={[1, 2, 3, 4, 5]}>{(r) => <option value={r}>{r}</option>}</For>
    </select>
  );
}

function NumberInput(props: {
  value: number | undefined;
  decimal?: boolean;
  placeholder?: string;
  onChange: (v: number | undefined) => void;
}) {
  return (
    <input
      type="number"
      min="0"
      step={props.decimal ? "any" : "1"}
      placeholder={props.placeholder ?? ""}
      value={props.value ?? ""}
      onChange={(e) => {
        const raw = e.currentTarget.value.trim();
        if (raw === "") return props.onChange(undefined);
        const n = Number(raw);
        if (!Number.isFinite(n) || n < 0) return;
        props.onChange(props.decimal ? n : Math.floor(n));
      }}
    />
  );
}
