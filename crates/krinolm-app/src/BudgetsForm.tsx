import { For, Index, Show } from "solid-js";
import type { Document } from "yaml";
import {
  addSeqItem,
  type BudgetSpec,
  type ConfigView,
  freshName,
  move,
  removeAt,
  setNumbers,
  setScope,
  setValue,
} from "./configDoc";

type Props = {
  view: ConfigView;
  apply: (fn: (d: Document) => void) => void;
};

/** Tier with the smallest model: the natural target of a downgrade. */
function cheapestTier(v: ConfigView): string | undefined {
  const rank = (t: string) => v.models[v.tiers[t]?.model ?? ""]?.rank ?? 99;
  return Object.keys(v.tiers).sort((a, b) => rank(a) - rank(b))[0];
}

export default function BudgetsForm(props: Props) {
  const budgets = () => props.view.budgets ?? [];

  const add = () =>
    props.apply((d) =>
      addSeqItem(
        d,
        ["budgets"],
        {
          name: freshName(
            "budget",
            budgets().map((b) => b.name ?? ""),
          ),
          window: "day",
          metric: "cost_usd",
          limit: 10,
          warn_at: [0.8],
          mode: "soft",
        },
        ["warn_at"],
      ),
    );

  return (
    <div class="budgets-form">
      <p class="muted small">
        Limits on what the requests passing through KrinoLM cost, or on how many there are, per day, week or month
        (local time). <strong>Soft</strong> budgets notify; <strong>enforce</strong> budgets also act, in active mode:
        new conversations move to a cheaper tier, or requests are blocked. They count this Mac's traffic only.
      </p>
      <Show when={budgets().length === 0}>
        <p class="muted small">No budgets yet.</p>
      </Show>
      <Index each={budgets()}>
        {(b, i) => (
          <BudgetCard
            budget={b()}
            index={i}
            count={budgets().length}
            view={props.view}
            apply={props.apply}
          />
        )}
      </Index>
      <button class="secondary small" onClick={add}>
        + Budget
      </button>
    </div>
  );
}

function BudgetCard(props: {
  budget: BudgetSpec;
  index: number;
  count: number;
  view: ConfigView;
  apply: (fn: (d: Document) => void) => void;
}) {
  const p = (k: string) => ["budgets", props.index, k];
  const b = () => props.budget ?? {};
  const mode = () => b().mode ?? "soft";
  const metric = () => b().metric ?? "cost_usd";
  const warn = () => (b().warn_at ?? [0.8]).map((w) => Math.round(w * 100)).join(", ");

  const setMode = (m: string) =>
    props.apply((d) => {
      setValue(d, p("mode"), m);
      if (m === "soft") {
        setValue(d, p("on_exceed"), undefined);
        setValue(d, p("downgrade_to"), undefined);
      } else if (!b().on_exceed) {
        setValue(d, p("on_exceed"), "downgrade");
        setValue(d, p("downgrade_to"), cheapestTier(props.view));
      }
    });

  const setAction = (a: string) =>
    props.apply((d) => {
      setValue(d, p("on_exceed"), a);
      setValue(d, p("downgrade_to"), a === "downgrade" ? (b().downgrade_to ?? cheapestTier(props.view)) : undefined);
    });

  return (
    <div class="profile budget">
      <div class="rule-head">
        <input
          class="name"
          value={b().name ?? ""}
          onChange={(e) => props.apply((d) => setValue(d, p("name"), e.currentTarget.value.trim()))}
        />
        <span class="spacer" />
        <button
          class="icon"
          title="Move up"
          disabled={props.index === 0}
          onClick={() => props.apply((d) => move(d, ["budgets"], props.index, props.index - 1))}
        >
          ↑
        </button>
        <button
          class="icon"
          title="Move down"
          disabled={props.index === props.count - 1}
          onClick={() => props.apply((d) => move(d, ["budgets"], props.index, props.index + 1))}
        >
          ↓
        </button>
        <button class="icon" title="Delete budget" onClick={() => props.apply((d) => removeAt(d, ["budgets"], props.index))}>
          ✕
        </button>
      </div>

      <div class="form-row">
        <label class="field">
          <span>Limit</span>
          <div class="inline-inputs">
            <input
              type="number"
              min="0"
              step={metric() === "cost_usd" ? "any" : "1"}
              value={b().limit ?? ""}
              onChange={(e) => {
                const n = Number(e.currentTarget.value);
                if (Number.isFinite(n) && n > 0) props.apply((d) => setValue(d, p("limit"), n));
              }}
            />
            <select value={metric()} onChange={(e) => props.apply((d) => setValue(d, p("metric"), e.currentTarget.value))}>
              <option value="cost_usd">USD</option>
              <option value="requests">requests</option>
            </select>
            <select value={b().window ?? "day"} onChange={(e) => props.apply((d) => setValue(d, p("window"), e.currentTarget.value))}>
              <option value="day">per day</option>
              <option value="week">per week</option>
              <option value="month">per month</option>
            </select>
          </div>
        </label>
        <label class="field">
          <span>Notify at (% of the limit)</span>
          <input
            value={warn()}
            placeholder="e.g. 50, 80"
            onChange={(e) => {
              const values = e.currentTarget.value
                .split(/[,\s]+/)
                .filter(Boolean)
                .map(Number)
                .filter((n) => Number.isFinite(n) && n > 0 && n < 100)
                .map((n) => n / 100);
              props.apply((d) => setNumbers(d, p("warn_at"), [...new Set(values)].sort((x, y) => x - y)));
            }}
          />
          <small>Always also when the limit is reached.</small>
        </label>
      </div>

      <div class="form-row">
        <label class="field">
          <span>Counts requests served by</span>
          <select
            value={b().scope?.model ?? ""}
            onChange={(e) => props.apply((d) => setScope(d, props.index, "model", e.currentTarget.value))}
          >
            <option value="">any model</option>
            <For each={Object.keys(props.view.models)}>{(m) => <option value={m}>{m}</option>}</For>
          </select>
        </label>
        <label class="field">
          <span>Profile</span>
          <select
            value={b().scope?.profile ?? ""}
            onChange={(e) => props.apply((d) => setScope(d, props.index, "profile", e.currentTarget.value))}
          >
            <option value="">any profile</option>
            <For each={Object.keys(props.view.profiles)}>{(m) => <option value={m}>{m}</option>}</For>
          </select>
        </label>
        <label class="field">
          <span>Tier</span>
          <select
            value={b().scope?.tier ?? ""}
            onChange={(e) => props.apply((d) => setScope(d, props.index, "tier", e.currentTarget.value))}
          >
            <option value="">any tier</option>
            <For each={Object.keys(props.view.tiers)}>{(m) => <option value={m}>{m}</option>}</For>
          </select>
        </label>
      </div>

      <div class="form-row">
        <label class="field">
          <span>When the limit is reached</span>
          <select value={mode() === "soft" ? "soft" : (b().on_exceed ?? "downgrade")} onChange={(e) => {
            const v = e.currentTarget.value;
            if (v === "soft") setMode("soft");
            else if (mode() === "soft") {
              setMode("enforce");
              if (v === "block") setAction("block");
            } else setAction(v);
          }}>
            <option value="soft">Notify only (soft)</option>
            <option value="downgrade">Move new conversations to a cheaper tier</option>
            <option value="block">Block requests</option>
          </select>
          <small>
            {mode() === "soft"
              ? "Nothing changes in the routing."
              : b().on_exceed === "block"
                ? "Claude Code gets an error explaining which budget is used up, until the window resets."
                : "Conversations already running keep their model, so the prompt cache is not rebuilt."}
          </small>
        </label>
        <Show when={mode() === "enforce" && b().on_exceed === "downgrade"}>
          <label class="field">
            <span>Cheaper tier</span>
            <select
              value={b().downgrade_to ?? ""}
              onChange={(e) => props.apply((d) => setValue(d, p("downgrade_to"), e.currentTarget.value))}
            >
              <For each={Object.keys(props.view.tiers)}>
                {(t) => (
                  <option value={t}>
                    {t} ({props.view.tiers[t]?.model})
                  </option>
                )}
              </For>
            </select>
          </label>
        </Show>
      </div>
    </div>
  );
}
