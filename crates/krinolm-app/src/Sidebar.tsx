import { For, type JSX, Show } from "solid-js";
import type { ProxyStatus_Serialize as ProxyStatus } from "./bindings";

export type Page = "status" | "costs" | "rules" | "settings";

type Props = {
  page: Page;
  onNavigate: (p: Page) => void;
  status: ProxyStatus | null;
  busy: boolean;
  /** Worst budget level, to flag the Status page. */
  budgetLevel: "ok" | "warning" | "exceeded" | null;
  onStart: () => void;
  onStop: () => void;
};

const icon = (d: JSX.Element) => (
  <svg class="nav-icon" viewBox="0 0 20 20" aria-hidden="true">
    {d}
  </svg>
);

const ICONS: Record<Page, JSX.Element> = {
  status: icon(<path d="M2 10h3.5l2-5 4 10 2-5H18" />),
  costs: icon(
    <>
      <path d="M3 16.5h14" />
      <path d="M5.5 16.5V11M10 16.5V6M14.5 16.5V9" />
    </>,
  ),
  rules: icon(
    <>
      <path d="M3 10h5" />
      <path d="M8 10c3 0 4-5 8-5M8 10c3 0 4 5 8 5" />
    </>,
  ),
  settings: icon(
    <>
      <path d="M3 6h9M15 6h2M3 14h2M8 14h9" />
      <circle cx="13.5" cy="6" r="1.8" />
      <circle cx="6.5" cy="14" r="1.8" />
    </>,
  ),
};

const MAIN: { page: Page; label: string }[] = [
  { page: "status", label: "Status" },
  { page: "costs", label: "Costs" },
  { page: "rules", label: "Rules" },
];

const MODE_LABEL: Record<string, string> = {
  observe: "Observing",
  shadow: "Shadow routing",
  active: "Routing",
};

/**
 * A railway switch: the trunk comes in from the left and either runs straight
 * on (requested model) or is diverted (the router's choice). The diverted
 * branch shows the mode: off when observing, dashed in shadow mode (chosen but
 * not applied), solid when routing. The lamp at the junction is the state.
 */
function SwitchMark(props: { state: ProxyStatus["state"] | "unknown"; mode: string | null }) {
  const on = () => props.state === "running" || props.state === "external";
  const branch = () => (!on() ? "off" : props.mode === "active" ? "on" : props.mode === "shadow" ? "dashed" : "off");
  return (
    <svg class={`switch-mark ${props.state} branch-${branch()}`} viewBox="0 0 44 28" aria-hidden="true">
      <path class="track" d="M2 18h14" />
      <path class="track straight" d="M16 18h26" />
      <path class="track diverted" d="M16 18c8 0 10-12 26-12" />
      <circle class="lamp" cx="16" cy="18" r="3.4" />
    </svg>
  );
}

export default function Sidebar(props: Props) {
  const state = () => props.status?.state ?? "unknown";
  const mode = () => props.status?.mode ?? null;
  const running = () => state() === "running";
  const summary = () => {
    const s = props.status;
    if (!s) return "Starting…";
    switch (s.state) {
      case "running":
        return MODE_LABEL[s.mode ?? ""] ?? "Running";
      case "external":
        return MODE_LABEL[s.mode ?? ""] ?? "Running";
      case "error":
        return "Proxy error";
      default:
        return "Proxy stopped";
    }
  };

  const item = (page: Page, label: string) => (
    <li>
      <button
        class={`nav-item ${props.page === page ? "current" : ""}`}
        aria-current={props.page === page ? "page" : undefined}
        aria-label={label}
        title={label}
        onClick={() => props.onNavigate(page)}
      >
        {ICONS[page]}
        <span>{label}</span>
        <Show when={page === "status" && props.budgetLevel && props.budgetLevel !== "ok"}>
          <span
            class={`nav-flag ${props.budgetLevel}`}
            role="img"
            aria-label={props.budgetLevel === "exceeded" ? "A budget is used up" : "A budget is near its limit"}
            title={props.budgetLevel === "exceeded" ? "A budget is used up" : "A budget is near its limit"}
          />
        </Show>
      </button>
    </li>
  );

  return (
    <aside class="sidebar">
      <div class="brand">KrinoLM</div>
      <nav aria-label="Pages">
        <ul class="nav-list">
          <For each={MAIN}>{(m) => item(m.page, m.label)}</For>
        </ul>
      </nav>
      <div class="sidebar-foot">
        <ul class="nav-list">{item("settings", "Settings")}</ul>
        <div class="proxy-block" aria-live="polite">
          <button class="proxy-summary" onClick={() => props.onNavigate("status")} title="Open Status">
            <SwitchMark state={state()} mode={mode()} />
            <span class="proxy-text">
              <span class="proxy-state">{summary()}</span>
              <Show when={props.status && props.status.state !== "stopped"}>
                <span class="proxy-addr">{props.status!.listen}</span>
              </Show>
            </span>
          </button>
          <Show when={state() === "external"}>
            <p class="proxy-note">Started outside the app</p>
          </Show>
          <Show when={state() !== "external"}>
            <button
              class="proxy-toggle"
              disabled={props.busy || !props.status}
              onClick={() => (running() ? props.onStop() : props.onStart())}
            >
              {running() ? "Stop proxy" : "Start proxy"}
            </button>
          </Show>
        </div>
      </div>
    </aside>
  );
}
