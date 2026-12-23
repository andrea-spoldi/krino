// Form edits on router.yaml, applied to the YAML document rather than to a
// plain object, so comments, key order and formatting survive.
//
// Every edit parses the current text, changes the Document, and then rewrites
// only the lines that changed: the original and the edited documents are both
// serialized with the same options, diffed line by line, and lines that did
// not change are copied from the original text untouched (so hand-aligned
// comments and spacing stay exactly as the user wrote them).

import { isMap, isSeq, parseDocument, type Document, type YAMLMap, type YAMLSeq, Scalar } from "yaml";

const OPTS = { lineWidth: 0, flowCollectionPadding: true } as const;

export type Path = (string | number)[];

export type Range = { min?: number; max?: number };
export type Condition = {
  context_tokens?: Range;
  max_tokens?: Range;
  message_count?: Range;
  user_turns?: Range;
  tool_count?: Range;
  tools?: boolean;
  thinking?: boolean;
  images?: boolean;
  in_tool_loop?: boolean;
  requested_model?: string;
  last_user_message?: string;
  system_prompt?: string;
};
export type Rule = { name: string; when: Condition; tier: string };
export type Policy = "honor" | "override" | "downgrade_only";
export type Profile = {
  client_model_policy?: Policy;
  sticky?: boolean;
  allow_escalation?: boolean;
  default_tier?: string;
  rules?: Rule[];
};
export type Tier = { model?: string; effort?: string };
export type PriceSpec = {
  input?: number;
  output?: number;
  cache_write?: number;
  cache_read?: number;
  long_context?: { above_tokens?: number; input?: number; output?: number; cache_write?: number; cache_read?: number };
};
export type ModelSpec = {
  rank?: number;
  context_window?: number;
  max_output?: number;
  thinking?: boolean;
  thinking_modes?: string[];
  forced_tool_choice?: boolean;
  sampling_params?: boolean;
  fallback_to?: string[];
  price?: PriceSpec;
  provider?: string;
  upstream_model?: string;
};
export type BudgetSpec = {
  name?: string;
  scope?: { model?: string; profile?: string; tier?: string };
  window?: "day" | "week" | "month";
  metric?: "cost_usd" | "requests";
  limit?: number;
  warn_at?: number[];
  mode?: "soft" | "enforce";
  on_exceed?: "downgrade" | "block";
  downgrade_to?: string;
};
export type ConfigView = {
  default_profile?: string;
  budgets?: BudgetSpec[];
  providers?: Record<string, { kind?: string; region?: string; auth?: string; profile?: string; bearer_env?: string }>;
  models: Record<string, ModelSpec>;
  families?: Record<string, number>;
  tiers: Record<string, Tier>;
  profiles: Record<string, Profile>;
  session?: { ttl_minutes?: number };
};

export type Parsed = { ok: true; view: ConfigView } | { ok: false; message: string; line: number | null };

/** Reads the text for the form. Only YAML syntax errors make it unusable. */
export function parse(text: string): Parsed {
  const doc = parseDocument(text, { prettyErrors: true });
  if (doc.errors.length > 0) {
    const e = doc.errors[0];
    return { ok: false, message: e.message.split("\n")[0], line: e.linePos?.[0]?.line ?? null };
  }
  const js = (doc.toJS() ?? {}) as Partial<ConfigView>;
  const obj = (v: unknown) => (v && typeof v === "object" && !Array.isArray(v) ? v : {});
  return {
    ok: true,
    view: {
      ...js,
      models: obj(js.models) as ConfigView["models"],
      tiers: obj(js.tiers) as ConfigView["tiers"],
      profiles: obj(js.profiles) as ConfigView["profiles"],
    },
  };
}

/** Applies `fn` to the document parsed from `text` and returns the new text. */
export function edit(text: string, fn: (doc: Document) => void): string {
  const doc = parseDocument(text);
  if (doc.errors.length > 0) throw new Error("the YAML has a syntax error");
  const before = parseDocument(text).toString(OPTS);
  fn(doc);
  const after = doc.toString(OPTS);
  return splice(text, before, after);
}

/**
 * Rewrites `original` so that it reads like `after`, keeping every line that
 * `before` (the normalized original) and `after` have in common. Falls back to
 * `after` when normalization changed the line count, since then lines of
 * `before` no longer map one-to-one to lines of `original`.
 */
export function splice(original: string, before: string, after: string): string {
  if (before === after) return original;
  const o = original.split("\n");
  const b = before.split("\n");
  const a = after.split("\n");
  // Normalization adds a final newline when the original has none.
  if (o.length + 1 === b.length && b[b.length - 1] === "") o.push("");
  if (o.length !== b.length) return after;

  // LCS table over lines (config files are small).
  const n = b.length;
  const m = a.length;
  const lcs: Uint16Array[] = Array.from({ length: n + 1 }, () => new Uint16Array(m + 1));
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--)
      lcs[i][j] = b[i] === a[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);

  const out: string[] = [];
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && b[i] === a[j]) {
      out.push(o[i]);
      i++;
      j++;
    } else if (j < m && (i >= n || lcs[i][j + 1] >= lcs[i + 1][j])) {
      out.push(a[j++]);
    } else {
      i++;
    }
  }
  return out.join("\n");
}

// ---- edits ------------------------------------------------------------------

/** Sets a value; `undefined` removes the key. */
export function setValue(doc: Document, path: Path, value: unknown) {
  if (value === undefined || value === "") {
    if (doc.hasIn(path)) doc.deleteIn(path);
    return;
  }
  const node = doc.getIn(path, true);
  if (node instanceof Scalar && (typeof value !== "object" || value === null)) {
    node.value = value;
    return;
  }
  doc.setIn(path, doc.createNode(value));
}

/** Sets a range bound inside a condition, creating the range as needed. */
export function setBound(doc: Document, condPath: Path, bound: "min" | "max", value: number | undefined) {
  if (!doc.hasIn(condPath)) {
    if (value === undefined) return;
    const range = doc.createNode({ [bound]: value }) as YAMLMap;
    range.flow = true;
    doc.setIn(condPath, range);
    return;
  }
  setValue(doc, [...condPath, bound], value);
}

export function addRule(doc: Document, profile: string, rule: Rule) {
  const path = ["profiles", profile, "rules"];
  const node = doc.createNode(rule) as YAMLMap;
  const when = node.get("when", true);
  if (isMap(when)) when.flow = true;
  const seq = doc.getIn(path, true);
  if (isSeq(seq)) seq.items.push(node);
  else doc.setIn(path, seqOf(doc, node));
}

function seqOf(doc: Document, item: unknown) {
  const seq = doc.createNode([]) as YAMLSeq;
  seq.flow = false;
  seq.items.push(item);
  return seq;
}

export function removeAt(doc: Document, seqPath: Path, index: number) {
  const seq = doc.getIn(seqPath, true);
  if (!isSeq(seq)) return;
  seq.items.splice(index, 1);
  if (seq.items.length === 0) doc.deleteIn(seqPath);
}

export function move(doc: Document, seqPath: Path, from: number, to: number) {
  const seq = doc.getIn(seqPath, true);
  if (!isSeq(seq) || to < 0 || to >= seq.items.length) return;
  const [item] = seq.items.splice(from, 1);
  seq.items.splice(to, 0, item);
}

/** Adds a map entry (profile, tier) at the end of a top-level section. */
export function addEntry(doc: Document, section: string, key: string, value: unknown, flow = false) {
  const node = doc.createNode(value) as YAMLMap;
  node.flow = flow;
  const map = doc.get(section, true);
  if (isMap(map)) map.set(key, node);
  else doc.set(section, doc.createNode({ [key]: value }));
}

export function removeEntry(doc: Document, section: string, key: string) {
  const map = doc.get(section, true);
  if (isMap(map)) map.delete(key);
}

/** Renames a map key in place (position and comments kept). */
export function renameKey(doc: Document, section: string, from: string, to: string) {
  const map = doc.get(section, true);
  if (!isMap(map) || from === to || map.has(to)) return false;
  const pair = map.items.find((p) => (p.key instanceof Scalar ? p.key.value : p.key) === from);
  if (!pair) return false;
  if (pair.key instanceof Scalar) pair.key.value = to;
  else pair.key = doc.createNode(to);
  return true;
}

/** Renames a profile, following the default_profile reference. */
export function renameProfile(doc: Document, from: string, to: string) {
  if (!renameKey(doc, "profiles", from, to)) return false;
  if (doc.get("default_profile") === from) setValue(doc, ["default_profile"], to);
  return true;
}

/** Renames a tier, following every default_tier and rule reference. */
export function renameTier(doc: Document, from: string, to: string) {
  if (!renameKey(doc, "tiers", from, to)) return false;
  const profiles = doc.get("profiles", true);
  if (!isMap(profiles)) return true;
  for (const pair of profiles.items) {
    const name = pair.key instanceof Scalar ? String(pair.key.value) : String(pair.key);
    if (doc.getIn(["profiles", name, "default_tier"]) === from) setValue(doc, ["profiles", name, "default_tier"], to);
    const rules = doc.getIn(["profiles", name, "rules"], true);
    if (!isSeq(rules)) continue;
    rules.items.forEach((_, i) => {
      if (doc.getIn(["profiles", name, "rules", i, "tier"]) === from)
        setValue(doc, ["profiles", name, "rules", i, "tier"], to);
    });
  }
  return true;
}

/** Renames a model, following tier models and every fallback_to list. */
export function renameModel(doc: Document, from: string, to: string) {
  if (!renameKey(doc, "models", from, to)) return false;
  for (const section of ["tiers", "models"] as const) {
    const map = doc.get(section, true);
    if (!isMap(map)) continue;
    for (const pair of map.items) {
      const name = pair.key instanceof Scalar ? String(pair.key.value) : String(pair.key);
      if (section === "tiers" && doc.getIn(["tiers", name, "model"]) === from) setValue(doc, ["tiers", name, "model"], to);
      if (section === "models") {
        const list = doc.getIn(["models", name, "fallback_to"], true);
        if (isSeq(list))
          list.items.forEach((item, i) => {
            if ((item instanceof Scalar ? item.value : item) === from) setValue(doc, ["models", name, "fallback_to", i], to);
          });
      }
    }
  }
  return true;
}

/** Replaces a flow list (fallback_to, thinking_modes); an empty list removes the key. */
export function setList(doc: Document, path: Path, items: string[]) {
  if (items.length === 0) {
    if (doc.hasIn(path)) doc.deleteIn(path);
    return;
  }
  const seq = doc.createNode(items) as YAMLSeq;
  seq.flow = true;
  doc.setIn(path, seq);
}

/** Sets a price field, creating `price` (flow) or `long_context` as needed. */
export function setPrice(doc: Document, model: string, key: string, value: number | undefined, longContext = false) {
  const pricePath = ["models", model, "price"];
  const path = longContext ? [...pricePath, "long_context", key] : [...pricePath, key];
  if (value === undefined) {
    setValue(doc, path, undefined);
    // An empty map would not be a valid price: drop it.
    for (const p of [[...pricePath, "long_context"], pricePath]) {
      const node = doc.getIn(p, true);
      if (isMap(node) && node.items.length === 0) doc.deleteIn(p);
    }
    return;
  }
  if (!doc.hasIn(pricePath)) {
    const node = doc.createNode({}) as YAMLMap;
    node.flow = true;
    doc.setIn(pricePath, node);
  }
  if (longContext && !doc.hasIn([...pricePath, "long_context"])) {
    const node = doc.createNode({}) as YAMLMap;
    node.flow = true;
    doc.setIn([...pricePath, "long_context"], node);
  }
  setValue(doc, path, value);
}

/** Tiers and fallback chains that point at a model (to warn before deleting it). */
export function modelUsers(view: ConfigView, model: string): string[] {
  const out: string[] = [];
  for (const [name, t] of Object.entries(view.tiers)) if (t?.model === model) out.push(`tier ${name}`);
  for (const [name, m] of Object.entries(view.models))
    if (name !== model && (m?.fallback_to ?? []).includes(model)) out.push(`fallback of ${name}`);
  return out;
}

/** Appends a block-style map to a sequence (created if missing); `flowKeys` stay inline. */
export function addSeqItem(doc: Document, path: Path, value: Record<string, unknown>, flowKeys: string[] = []) {
  const node = doc.createNode(value) as YAMLMap;
  node.flow = false;
  for (const k of flowKeys) {
    const child = node.get(k, true);
    if (isSeq(child) || isMap(child)) child.flow = true;
  }
  const seq = doc.getIn(path, true);
  if (isSeq(seq)) {
    seq.items.push(node);
    return;
  }
  doc.setIn(path, seqOf(doc, node));
  // A new top-level section gets a blank line before it.
  if (path.length === 1 && isMap(doc.contents)) {
    const pair = doc.contents.items.find((p) => (p.key instanceof Scalar ? p.key.value : p.key) === path[0]);
    if (pair) {
      // setIn leaves a plain string key: make it a node so it can carry the blank line.
      const key = pair.key instanceof Scalar ? pair.key : (doc.createNode(pair.key) as Scalar);
      key.spaceBefore = true;
      pair.key = key;
    }
  }
}

/** Sets one field of a budget's scope (flow map); an empty scope is removed. */
export function setScope(doc: Document, index: number, key: "model" | "profile" | "tier", value: string | undefined) {
  const path = ["budgets", index, "scope"];
  if (value === undefined || value === "") {
    if (doc.hasIn([...path, key])) doc.deleteIn([...path, key]);
    const node = doc.getIn(path, true);
    if (isMap(node) && node.items.length === 0) doc.deleteIn(path);
    return;
  }
  if (!doc.hasIn(path)) {
    const node = doc.createNode({}) as YAMLMap;
    node.flow = true;
    doc.setIn(path, node);
  }
  setValue(doc, [...path, key], value);
}

/** Replaces a flow list of numbers (an empty list is kept: it means "none"). */
export function setNumbers(doc: Document, path: Path, values: number[]) {
  const seq = doc.createNode(values) as YAMLSeq;
  seq.flow = true;
  doc.setIn(path, seq);
}

/** Profiles and rules that point at a tier (to warn before deleting it). */
export function tierUsers(view: ConfigView, tier: string): string[] {
  const out: string[] = [];
  for (const [name, p] of Object.entries(view.profiles)) {
    if (p?.default_tier === tier) out.push(`${name} (default)`);
    for (const r of p?.rules ?? []) if (r?.tier === tier) out.push(`${name} › ${r.name}`);
  }
  return out;
}

/** A name not yet used among `taken`, based on `base`. */
export function freshName(base: string, taken: string[]): string {
  if (!taken.includes(base)) return base;
  for (let i = 2; ; i++) if (!taken.includes(`${base}-${i}`)) return `${base}-${i}`;
}

// ---- condition metadata -----------------------------------------------------

export type ConditionKind = "range" | "bool" | "regex";
export const CONDITIONS: { key: keyof Condition; kind: ConditionKind; label: string; hint: string }[] = [
  { key: "context_tokens", kind: "range", label: "Context tokens", hint: "Estimated size of the whole request" },
  { key: "max_tokens", kind: "range", label: "max_tokens", hint: "Output limit the client asked for" },
  { key: "message_count", kind: "range", label: "Messages", hint: "Messages in the conversation" },
  { key: "user_turns", kind: "range", label: "User turns", hint: "Messages typed by the human" },
  { key: "tool_count", kind: "range", label: "Tools offered", hint: "Number of tools in the request" },
  { key: "tools", kind: "bool", label: "Has tools", hint: "The request offers tools" },
  { key: "thinking", kind: "bool", label: "Thinking on", hint: "Extended thinking requested" },
  { key: "images", kind: "bool", label: "Has images", hint: "The request contains images" },
  { key: "in_tool_loop", kind: "bool", label: "In tool loop", hint: "Last message is a tool result" },
  { key: "requested_model", kind: "regex", label: "Requested model", hint: "Regex on the model the client asked for" },
  { key: "last_user_message", kind: "regex", label: "Last user message", hint: "Regex on the last text the human typed" },
  { key: "system_prompt", kind: "regex", label: "System prompt", hint: "Regex on the system prompt" },
];

export const POLICIES: { value: Policy; label: string; hint: string }[] = [
  { value: "downgrade_only", label: "Downgrade only", hint: "Rules decide, never above the model the client asked for" },
  { value: "override", label: "Override", hint: "Rules decide, whatever the client asked for" },
  { value: "honor", label: "Honor", hint: "Keep the model the client asked for" },
];

export const EFFORTS = ["low", "medium", "high", "xhigh", "max"];

export const THINKING_MODES: { value: string; hint: string }[] = [
  { value: "adaptive", hint: "thinking.type: adaptive" },
  { value: "enabled", hint: "thinking.type: enabled (manual budget)" },
  { value: "disabled", hint: "thinking.type: disabled" },
  { value: "between_tools", hint: "thinking.type: between_tools" },
];

export const PRICE_FIELDS: { key: "input" | "output" | "cache_write" | "cache_read"; label: string }[] = [
  { key: "input", label: "Input" },
  { key: "output", label: "Output" },
  { key: "cache_write", label: "Cache write" },
  { key: "cache_read", label: "Cache read" },
];
