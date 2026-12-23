import { createResource, createEffect, For, on, Show } from "solid-js";
import { type BudgetStatus_Serialize as BudgetStatus, commands } from "./bindings";

type Props = {
  /** Bumped by the app on budget events, config changes and new requests. */
  refresh: number;
  onOpenRules: () => void;
};

const LEVEL = {
  ok: { icon: "●", label: "OK" },
  warning: { icon: "▲", label: "Near the limit" },
  exceeded: { icon: "■", label: "Used up" },
} as const;

function amount(b: BudgetStatus, v: number) {
  return b.metric === "cost_usd" ? `$${v.toFixed(2)}` : `${Math.round(v)}`;
}

function period(b: BudgetStatus) {
  return b.window === "day" ? "today" : b.window === "week" ? "this week" : "this month";
}

function resets(b: BudgetStatus) {
  const d = new Date(b.window_end_ms ?? 0);
  return b.window === "day"
    ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
    : d.toLocaleDateString([], { weekday: b.window === "week" ? "short" : undefined, day: "numeric", month: "short" });
}

function action(b: BudgetStatus) {
  if (b.mode === "soft") return "notify only";
  return b.on_exceed === "block" ? "then blocks requests" : `then new conversations go to ${b.downgrade_to}`;
}

function scope(b: BudgetStatus) {
  const parts = [b.scope.model, b.scope.profile && `profile ${b.scope.profile}`, b.scope.tier && `tier ${b.scope.tier}`];
  const s = parts.filter(Boolean).join(" · ");
  return s || "all requests";
}

export default function Budgets(props: Props) {
  const [list, { refetch }] = createResource(() => commands.budgetStatus().catch(() => [] as BudgetStatus[]));
  createEffect(on(() => props.refresh, () => refetch(), { defer: true }));

  return (
    <section class="card">
      <div class="row-between">
        <h2>Budgets</h2>
        <a href="#" class="small" onClick={(e) => (e.preventDefault(), props.onOpenRules())}>
          Edit in Rules
        </a>
      </div>
      <Show
        when={(list() ?? []).length > 0}
        fallback={
          <p class="muted small">
            No budgets. Add one in Rules → Form → Budgets to be notified, or to cap spending, per day, week or month.
          </p>
        }
      >
        <ul class="budget-list">
          <For each={list()}>
            {(b) => {
              const pct = () => (b.limit ? (b.used ?? 0) / (b.limit ?? 1) : 0);
              return (
                <li class={`budget-row ${b.level}`}>
                  <div class="budget-head">
                    <strong>{b.name}</strong>
                    <span class="muted small">{scope(b)}</span>
                    <span class={`level ${b.level}`}>
                      <span aria-hidden="true">{LEVEL[b.level].icon}</span> {LEVEL[b.level].label}
                    </span>
                  </div>
                  <div
                    class="meter"
                    role="meter"
                    aria-valuemin={0}
                    aria-valuemax={b.limit ?? 0}
                    aria-valuenow={b.used ?? 0}
                    aria-label={`${b.name}: ${amount(b, b.used ?? 0)} of ${amount(b, b.limit ?? 0)}`}
                    title={`${Math.round(pct() * 100)}%`}
                  >
                    <div class="meter-fill" style={{ width: `${Math.min(pct(), 1) * 100}%` }} />
                  </div>
                  <div class="muted small budget-foot">
                    <span>
                      {amount(b, b.used ?? 0)} of {amount(b, b.limit ?? 0)}
                      {b.metric === "requests" ? " requests" : ""} {period(b)} ({Math.round(pct() * 100)}%)
                    </span>
                    <span>
                      {b.mode === "enforce" ? "enforce" : "soft"}: {action(b)} · resets {resets(b)}
                    </span>
                  </div>
                </li>
              );
            }}
          </For>
        </ul>
      </Show>
    </section>
  );
}
