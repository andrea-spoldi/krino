import { createEffect, createMemo, createSignal, For, on, onCleanup, Show } from "solid-js";
import { commands, type Breakdown, type CostRange, type Dashboard } from "./bindings";
import { shortModel, usd } from "./format";

const RANGES: { value: CostRange; label: string }[] = [
  { value: "day", label: "24 hours" },
  { value: "week", label: "7 days" },
  { value: "month", label: "30 days" },
  { value: "all", label: "All" },
];

const n = (v: number | null | undefined) => v ?? 0;
const HOUR = 3_600_000;

function pct(part: number, whole: number): string {
  return whole > 0 ? `${Math.round((part / whole) * 100)}%` : "–";
}

/** Saved vs requested models, for a breakdown row. */
const saved = (b: Breakdown) => n(b.requested_cost_usd) - n(b.compared_cost_usd);

type Props = {
  /** Bumped on every live request, to refresh the numbers. */
  version: number;
};

export default function Costs(props: Props) {
  const [range, setRange] = createSignal<CostRange>("week");
  const [data, setData] = createSignal<Dashboard | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const [asTable, setAsTable] = createSignal(false);

  const load = async () => {
    try {
      setData(await commands.costDashboard(range(), -new Date().getTimezoneOffset()));
      setError(null);
    } catch (e) {
      setError(typeof e === "string" ? e : String(e));
    }
  };

  createEffect(on(range, load));
  // Live requests: refresh at most every 5 seconds.
  let timer: number | undefined;
  createEffect(
    on(
      () => props.version,
      () => {
        if (timer === undefined) timer = window.setTimeout(() => ((timer = undefined), load()), 5000);
      },
      { defer: true },
    ),
  );
  onCleanup(() => window.clearTimeout(timer));

  const totals = () => data()?.totals;
  const savedTotal = () => n(totals()?.requested_cost_usd) - n(totals()?.compared_cost_usd);

  return (
    <>
      <div class="filters">
        <div class="segmented" role="radiogroup" aria-label="Time range">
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
        <button class="secondary small" onClick={load}>
          Refresh
        </button>
      </div>

      <Show when={error()}>
        <p class="notice error">{error()}</p>
      </Show>

      <Show when={data()} fallback={<p class="muted">Loading…</p>}>
        {(d) => (
          <>
            <section class="stats">
              <div class="stat">
                <span class="label">Cost</span>
                <span class="value">{usd(n(d().totals.cost_usd))}</span>
                <span class="sub">
                  {d().totals.priced_requests} of {d().totals.requests - d().totals.errors} requests priced
                </span>
              </div>
              <div class="stat">
                <span class="label">Saved vs requested models</span>
                <span class="value">{usd(Math.max(0, savedTotal()))}</span>
                <span class="sub">
                  {pct(savedTotal(), n(d().totals.requested_cost_usd))} of {usd(n(d().totals.requested_cost_usd))}
                </span>
              </div>
              <div class="stat">
                <span class="label">Requests</span>
                <span class="value">{d().totals.requests}</span>
                <span class="sub">
                  {d().totals.rerouted} rerouted · {d().totals.errors} errors
                </span>
              </div>
              <div class="stat">
                <span class="label">Cache hit</span>
                <span class="value">{pct(n(d().totals.cache_hit_ratio), 1)}</span>
                <span class="sub">of input tokens read from cache</span>
              </div>
            </section>

            <Show when={d().totals.shadow_requests > 0}>
              <p class="notice info">
                Shadow mode: on {d().totals.shadow_requests} requests the router's choices would have cost{" "}
                <strong>{usd(n(d().totals.shadow_decided_usd))}</strong> instead of{" "}
                {usd(n(d().totals.shadow_actual_usd))}. Estimate without cache rebuilds; use{" "}
                <code>llm-router replay</code> for the full one.
              </p>
            </Show>

            <section class="card">
              <div class="row-between">
                <h2>Cost over time</h2>
                <button class="secondary small" onClick={() => setAsTable(!asTable())}>
                  {asTable() ? "Chart" : "Table"}
                </button>
              </div>
              <Show when={!asTable()} fallback={<SeriesTable d={d()} />}>
                <CostChart d={d()} />
              </Show>
            </section>

            <div class="grid-2">
              <section class="card">
                <h2>By model</h2>
                <ModelBars rows={d().by_model} total={n(d().totals.cost_usd)} />
              </section>
              <section class="card">
                <h2>By rule</h2>
                <BreakdownTable rows={d().by_rule} label="Rule" />
              </section>
            </div>

            <section class="card">
              <h2>Requested → served</h2>
              <BreakdownTable rows={d().by_route} label="Route" models />
            </section>

            <Show when={d().unpriced_models.length > 0}>
              <p class="muted small">
                No price for: {d().unpriced_models.join(", ")}. Add it to <code>router.yaml</code> (models.*.price)
                to include those requests in the costs.
              </p>
            </Show>
          </>
        )}
      </Show>
    </>
  );
}

// ------------------------------------------------------------------ chart

/** Cost had every comparable request gone to the model the client asked for. */
const baseline = (b: Dashboard["series"][number]) =>
  n(b.cost_usd) - n(b.compared_cost_usd) + n(b.requested_cost_usd);

function bucketLabel(ms: number, bucketMs: number, long = false): string {
  const d = new Date(ms);
  if (bucketMs <= HOUR) {
    const t = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
    return long ? `${d.toLocaleDateString([], { day: "numeric", month: "short" })} ${t}` : t;
  }
  return d.toLocaleDateString([], { day: "numeric", month: "short" });
}

/** "Nice" ticks for a $ axis: at most 4 steps, the top one just above the data. */
function ticks(max: number): number[] {
  if (max <= 0) return [0, 0.01, 0.02];
  const raw = max / 4;
  const mag = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * mag).find((s) => s >= raw) ?? raw;
  const count = Math.max(1, Math.ceil(max / step - 1e-9));
  return Array.from({ length: count + 1 }, (_, i) => i * step);
}

function CostChart(props: { d: Dashboard }) {
  const W = 960;
  const H = 260;
  const M = { top: 16, right: 132, bottom: 28, left: 56 };
  const iw = W - M.left - M.right;
  const ih = H - M.top - M.bottom;
  const [hover, setHover] = createSignal<number | null>(null);

  const s = () => props.d.series;
  const bucketMs = () => n(props.d.bucket_ms);
  const yTicks = createMemo(() => ticks(Math.max(...s().map((b) => Math.max(n(b.cost_usd), baseline(b))), 0)));
  const yMax = () => yTicks()[yTicks().length - 1] || 1;
  const x = (i: number) => M.left + (s().length <= 1 ? iw / 2 : (i / (s().length - 1)) * iw);
  const y = (v: number) => M.top + ih - (v / yMax()) * ih;
  const path = (f: (b: Dashboard["series"][number]) => number) =>
    s()
      .map((b, i) => `${i === 0 ? "M" : "L"}${x(i).toFixed(1)},${y(f(b)).toFixed(1)}`)
      .join(" ");

  const xTickIdx = createMemo(() => {
    const count = Math.min(8, s().length);
    const step = Math.max(1, Math.round((s().length - 1) / Math.max(1, count - 1)));
    return s()
      .map((_, i) => i)
      .filter((i) => i % step === 0);
  });

  // Direct labels at the line ends, nudged apart when they would collide.
  const endLabels = createMemo(() => {
    const last = s()[s().length - 1];
    if (!last) return [];
    let a = y(n(last.cost_usd));
    let b = y(baseline(last));
    if (Math.abs(a - b) < 14) {
      const mid = (a + b) / 2;
      [a, b] = a <= b ? [mid - 7, mid + 7] : [mid + 7, mid - 7];
    }
    return [
      { y: b, text: "On requested models", cls: "series-2" },
      { y: a, text: "Actual cost", cls: "series-1" },
    ];
  });

  const hb = () => (hover() == null ? null : s()[hover()!]);

  return (
    <div class="viz-root chart">
      <div class="legend" aria-hidden="true">
        <span><i class="swatch series-1" />Actual cost</span>
        <span><i class="swatch series-2" />On requested models</span>
      </div>
      <svg viewBox={`0 0 ${W} ${H}`} role="img" aria-label="Cost over time: actual versus requested models">
        <For each={yTicks()}>
          {(t) => (
            <>
              <line class="grid" x1={M.left} x2={M.left + iw} y1={y(t)} y2={y(t)} />
              <text class="axis" x={M.left - 8} y={y(t) + 4} text-anchor="end">
                {usd(t)}
              </text>
            </>
          )}
        </For>
        <For each={xTickIdx()}>
          {(i) => (
            <text class="axis" x={x(i)} y={H - 8} text-anchor="middle">
              {bucketLabel(n(s()[i].start_ms), bucketMs())}
            </text>
          )}
        </For>

        <path class="line series-2" d={path(baseline)} />
        <path class="line series-1" d={path((b) => n(b.cost_usd))} />

        <For each={endLabels()}>
          {(l) => (
            <text class="end-label" x={M.left + iw + 8} y={l.y + 4}>
              <tspan class={`dot ${l.cls}`}>●</tspan> {l.text}
            </text>
          )}
        </For>

        <Show when={hb()}>
          {(b) => (
            <>
              <line class="crosshair" x1={x(hover()!)} x2={x(hover()!)} y1={M.top} y2={M.top + ih} />
              <circle class="marker series-2" cx={x(hover()!)} cy={y(baseline(b()))} r="4.5" />
              <circle class="marker series-1" cx={x(hover()!)} cy={y(n(b().cost_usd))} r="4.5" />
            </>
          )}
        </Show>

        {/* Hit targets: one full-height column per bucket. */}
        <For each={s()}>
          {(_, i) => {
            const w = s().length <= 1 ? iw : iw / (s().length - 1);
            return (
              <rect
                class="hit"
                x={x(i()) - w / 2}
                y={M.top}
                width={w}
                height={ih}
                onMouseEnter={() => setHover(i())}
                onMouseLeave={() => setHover(null)}
              />
            );
          }}
        </For>
      </svg>
      <Show when={hb()}>
        {(b) => (
          <div
            class="tooltip"
            style={{
              left: `${(x(hover()!) / W) * 100}%`,
              transform: `translateX(${hover()! > s().length / 2 ? "-105%" : "5%"})`,
            }}
          >
            <div class="tt-title">{bucketLabel(n(b().start_ms), bucketMs(), true)}</div>
            <div><i class="swatch series-1" />Actual <strong>{usd(n(b().cost_usd))}</strong></div>
            <div><i class="swatch series-2" />On requested <strong>{usd(baseline(b()))}</strong></div>
            <div class="muted">{b().requests} requests</div>
          </div>
        )}
      </Show>
    </div>
  );
}

function SeriesTable(props: { d: Dashboard }) {
  return (
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th>{n(props.d.bucket_ms) <= HOUR ? "Hour" : "Day"}</th>
            <th class="num">Requests</th>
            <th class="num">Actual cost</th>
            <th class="num">On requested models</th>
          </tr>
        </thead>
        <tbody>
          <For each={[...props.d.series].reverse()}>
            {(b) => (
              <tr>
                <td>{bucketLabel(n(b.start_ms), n(props.d.bucket_ms), true)}</td>
                <td class="num">{b.requests}</td>
                <td class="num">{usd(n(b.cost_usd))}</td>
                <td class="num">{usd(baseline(b))}</td>
              </tr>
            )}
          </For>
        </tbody>
      </table>
    </div>
  );
}

function ModelBars(props: { rows: Breakdown[]; total: number }) {
  const max = () => Math.max(...props.rows.map((r) => n(r.cost_usd)), 0);
  return (
    <Show when={props.rows.length > 0} fallback={<p class="muted">No requests in this range.</p>}>
      <div class="bars">
        <For each={props.rows}>
          {(r) => (
            <div class="bar-row" title={`${r.requests} requests`}>
              <span class="bar-label">{shortModel(r.key)}</span>
              <span class="bar-track">
                <span class="bar series-1" style={{ width: `${max() > 0 ? (n(r.cost_usd) / max()) * 100 : 0}%` }} />
              </span>
              <span class="bar-value">
                {usd(n(r.cost_usd))} <span class="muted">· {pct(n(r.cost_usd), props.total)}</span>
              </span>
            </div>
          )}
        </For>
      </div>
    </Show>
  );
}

function BreakdownTable(props: { rows: Breakdown[]; label: string; models?: boolean }) {
  const fmtKey = (k: string) =>
    props.models ? k.split(" → ").map(shortModel).join(" → ") : k;
  return (
    <Show when={props.rows.length > 0} fallback={<p class="muted">No requests in this range.</p>}>
      <div class="table-wrap short">
        <table>
          <thead>
            <tr>
              <th>{props.label}</th>
              <th class="num">Requests</th>
              <th class="num">Cost</th>
              <th class="num">Saved</th>
            </tr>
          </thead>
          <tbody>
            <For each={props.rows}>
              {(r) => (
                <tr>
                  <td>{fmtKey(r.key)}</td>
                  <td class="num">{r.requests}</td>
                  <td class="num">{usd(n(r.cost_usd))}</td>
                  <td class="num">{saved(r) > 0 ? usd(saved(r)) : "–"}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
      </div>
    </Show>
  );
}
