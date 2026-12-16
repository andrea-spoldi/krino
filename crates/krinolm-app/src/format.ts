import type { RequestEvent_Serialize as RequestEvent } from "./bindings";

/** "claude-opus-5-5" -> "opus-5-5"; keeps router/* and unknown names. */
export function shortModel(m: string | null | undefined): string {
  if (!m) return "—";
  return m.startsWith("claude-") ? m.slice("claude-".length) : m;
}

export function time(tsMs: number | null): string {
  if (tsMs == null) return "–";
  return new Date(tsMs).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

export function tokens(n: number | null | undefined): string {
  if (n == null) return "–";
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 10_000) return `${Math.round(n / 1000)}k`;
  if (n >= 1_000) return `${(n / 1000).toFixed(1)}k`;
  return String(n);
}

export function usd(v: number | null | undefined): string {
  if (v == null) return "–";
  if (v === 0) return "$0";
  if (Math.abs(v) >= 1) return `$${v.toFixed(2)}`;
  // Below $1: two significant digits, at least two decimals ($0.40, $0.017, $0.0012).
  const decimals = Math.max(2, 1 - Math.floor(Math.log10(Math.abs(v))));
  return `$${v.toFixed(decimals)}`;
}

export function ms(v: number | null | undefined): string {
  if (v == null) return "–";
  return v >= 10_000 ? `${(v / 1000).toFixed(0)}s` : v >= 1000 ? `${(v / 1000).toFixed(1)}s` : `${v}ms`;
}

export const isMessages = (e: RequestEvent) => e.path === "/v1/messages";
export const isError = (e: RequestEvent) => e.status >= 400 || (e.error != null && e.error !== "");
/** Served by a model other than the one requested (active routing or fallback). */
export const isRerouted = (e: RequestEvent) =>
  e.requested_model != null && e.served_model != null && e.requested_model !== e.served_model;
/** Shadow mode: the router would have picked another model. */
export const wouldReroute = (e: RequestEvent) =>
  e.routing_mode === "shadow" && e.decision_model != null && e.decision_model !== e.served_model;
