import { createMemo, createSignal, For, Show } from "solid-js";
import type { ProxyStatus_Serialize as ProxyStatus, RequestEvent_Serialize as RequestEvent } from "./bindings";
import { isError, isMessages, isRerouted, ms, shortModel, time, tokens, usd, wouldReroute } from "./format";

type Props = {
  status: ProxyStatus | null;
  requests: RequestEvent[];
  busy: boolean;
  onStart: () => void;
  onStop: () => void;
  onReload: () => void;
};

export default function Status(props: Props) {
  const [allEndpoints, setAllEndpoints] = createSignal(false);
  const [copied, setCopied] = createSignal(false);

  const rows = createMemo(() => (allEndpoints() ? props.requests : props.requests.filter(isMessages)));

  const summary = createMemo(() => {
    const msgs = props.requests.filter(isMessages);
    let cost = 0;
    let requestedCost = 0;
    let compared = 0;
    for (const e of msgs) {
      if (e.cost_usd != null && e.requested_cost_usd != null && !e.requested_model?.startsWith("router/")) {
        cost += e.cost_usd;
        requestedCost += e.requested_cost_usd;
        compared += 1;
      }
    }
    return {
      total: msgs.length,
      rerouted: msgs.filter(isRerouted).length,
      would: msgs.filter(wouldReroute).length,
      errors: msgs.filter(isError).length,
      cost,
      requestedCost,
      compared,
    };
  });

  const launchCommand = () => `ANTHROPIC_BASE_URL=http://${props.status?.listen ?? "127.0.0.1:8787"} claude`;
  const copy = async () => {
    await navigator.clipboard.writeText(launchCommand());
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  };

  return (
    <>
      <section class="card">
        <div class="row-between">
          <h2>Proxy</h2>
          <Show when={props.status}>
            {(st) => (
              <div class="actions inline">
                <Show when={st().state === "running" && st().mode !== "observe"}>
                  <button class="secondary small" disabled={props.busy} onClick={props.onReload}>
                    Reload config
                  </button>
                </Show>
                <Show
                  when={st().state === "running"}
                  fallback={
                    <button class="small" disabled={props.busy || st().state === "external"} onClick={props.onStart}>
                      Start proxy
                    </button>
                  }
                >
                  <button class="secondary small" disabled={props.busy} onClick={props.onStop}>
                    Stop proxy
                  </button>
                </Show>
              </div>
            )}
          </Show>
        </div>
        <Show when={props.status} fallback={<p class="muted">Loading…</p>}>
          {(st) => (
            <>
              <dl>
                <dt>Address</dt>
                <dd><code>{st().listen}</code></dd>
                <dt>Mode</dt>
                <dd>{st().mode ?? "—"}</dd>
              </dl>
              <Show when={st().message}>
                <p class={st().state === "error" ? "error" : "muted"}>{st().message}</p>
              </Show>
            </>
          )}
        </Show>
      </section>

      <section class="stats">
        <div class="stat">
          <span class="label">Requests</span>
          <span class="value">{summary().total}</span>
        </div>
        <div class="stat">
          <span class="label">{summary().would > 0 && summary().rerouted === 0 ? "Would reroute" : "Rerouted"}</span>
          <span class="value">{summary().would > 0 && summary().rerouted === 0 ? summary().would : summary().rerouted}</span>
        </div>
        <div class="stat">
          <span class="label">Errors</span>
          <span class={`value ${summary().errors > 0 ? "error" : ""}`}>{summary().errors}</span>
        </div>
        <div class="stat">
          <span class="label">Cost vs requested models</span>
          <span class="value">
            {usd(summary().cost)}
            <Show when={summary().requestedCost > summary().cost}>
              <span class="muted small"> instead of {usd(summary().requestedCost)}</span>
            </Show>
          </span>
        </div>
      </section>

      <section class="card">
        <div class="row-between">
          <h2>Requests</h2>
          <label class="check small">
            <input type="checkbox" checked={allEndpoints()} onChange={(e) => setAllEndpoints(e.currentTarget.checked)} />
            All endpoints
          </label>
        </div>
        <Show
          when={rows().length > 0}
          fallback={<p class="muted">No requests yet. Start Claude Code through the proxy (below) and they appear here live.</p>}
        >
          <div class="table-wrap">
            <table>
              <thead>
                <tr>
                  <th>Time</th>
                  <th>Model</th>
                  <th>Rule</th>
                  <th class="num">In</th>
                  <th class="num">Out</th>
                  <th class="num">Cache</th>
                  <th class="num">Latency</th>
                  <th class="num">Cost</th>
                </tr>
              </thead>
              <tbody>
                <For each={rows()}>
                  {(e) => (
                    <tr class={isError(e) ? "row-error" : ""}>
                      <td class="mono">{time(e.ts_ms)}</td>
                      <td>
                        <Show when={isMessages(e)} fallback={<span class="muted">{e.method} {e.path}</span>}>
                          <Show when={isRerouted(e)} fallback={<span>{shortModel(e.served_model)}</span>}>
                            <span class="muted">{shortModel(e.requested_model)}</span> → <strong>{shortModel(e.served_model)}</strong>
                          </Show>
                          <Show when={wouldReroute(e)}>
                            <span class="tag shadow" title="Shadow mode: not applied">would: {shortModel(e.decision_model)}</span>
                          </Show>
                        </Show>
                        <Show when={e.fallback}>
                          <span class="tag warn" title={e.fallback ?? ""}>fallback</span>
                        </Show>
                        <Show when={isError(e)}>
                          <span class="tag err" title={e.error ?? ""}>{e.status >= 400 ? e.status : "error"}</span>
                        </Show>
                        <Show when={!e.completed && !isError(e)}>
                          <span class="tag warn">incomplete</span>
                        </Show>
                      </td>
                      <td class="muted">{e.rule ?? "–"}</td>
                      <td class="num">{tokens(e.input_tokens)}</td>
                      <td class="num">{tokens(e.output_tokens)}</td>
                      <td class="num">{tokens(e.cache_read_tokens)}</td>
                      <td class="num" title={`first byte ${ms(e.ttfb_ms)}`}>{ms(e.total_ms)}</td>
                      <td class="num">
                        {usd(e.cost_usd)}
                        <Show when={(e.requested_cost_usd ?? 0) > (e.cost_usd ?? Infinity)}>
                          <div class="muted small strike">{usd(e.requested_cost_usd)}</div>
                        </Show>
                      </td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
        </Show>
      </section>

      <section class="card">
        <h2>Use it from Claude Code</h2>
        <p class="muted">Until the launcher is ready, start Claude Code from a terminal with:</p>
        <div class="command">
          <code>{launchCommand()}</code>
          <button class="secondary small" onClick={copy}>{copied() ? "Copied" : "Copy"}</button>
        </div>
        <p class="muted small">
          If your Claude Code <code>settings.json</code> sets <code>ANTHROPIC_BASE_URL</code> in its <code>env</code>{" "}
          block, that value wins over the terminal. Check with <code>/status</code>.
        </p>
      </section>
    </>
  );
}
