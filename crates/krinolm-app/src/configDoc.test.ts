import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";
import {
  addEntry,
  addRule,
  edit,
  move,
  parse,
  removeAt,
  renameModel,
  renameProfile,
  setList,
  addSeqItem,
  setScope,
  setNumbers,
  setPrice,
  renameTier,
  setBound,
  setValue,
  splice,
} from "./configDoc";

const example = readFileSync(new URL("../../../router.example.yaml", import.meta.url), "utf8");

/** Lines of `b` not present in `a` (and vice versa), for compact assertions. */
function diff(a: string, b: string) {
  const al = a.split("\n");
  const bl = b.split("\n");
  return { removed: al.filter((l) => !bl.includes(l)), added: bl.filter((l) => !al.includes(l)) };
}

describe("edit", () => {
  it("changes one value and leaves every other line untouched", () => {
    const out = edit(example, (d) => setValue(d, ["profiles", "bilanciato", "sticky"], false));
    expect(diff(example, out)).toEqual({
      removed: ["    sticky: true            # one model per conversation: protects the prompt cache"],
      added: ["    sticky: false # one model per conversation: protects the prompt cache"],
    });
    // Hand-aligned comments elsewhere survive.
    expect(out).toContain("    allow_escalation: true  # a rule matching a later turn may move the session up, never down");
    expect(out).toContain("  small:        { model: claude-haiku-5-5 }");
  });

  it("keeps flow style when editing a condition", () => {
    const out = edit(example, (d) => setBound(d, ["profiles", "bilanciato", "rules", 0, "when", "context_tokens"], "min", 200000));
    expect(diff(example, out).added).toEqual(["        when: { context_tokens: { min: 200000 } }"]);
  });

  it("adds a condition range as flow map", () => {
    const out = edit(example, (d) => setBound(d, ["profiles", "risparmio", "rules", 1, "when", "user_turns"], "max", 3));
    expect(out).toContain('when: { last_user_message: "bug|errore|error|traceback|architettur|design", user_turns: { max: 3 } }');
  });

  it("moves, adds and removes rules", () => {
    const path = ["profiles", "risparmio", "rules"];
    let out = edit(example, (d) => move(d, path, 1, 0));
    let v = parse(out);
    expect(v.ok && v.view.profiles.risparmio.rules!.map((r) => r.name)).toEqual(["debug-o-design", "contesto-enorme"]);

    out = edit(out, (d) => addRule(d, "qualita", { name: "nuova", when: { tools: false }, tier: "small" }));
    expect(out).toContain("    rules:\n      - name: nuova\n        when: { tools: false }\n        tier: small");

    out = edit(out, (d) => removeAt(d, ["profiles", "qualita", "rules"], 0));
    v = parse(out);
    expect(v.ok && v.view.profiles.qualita.rules).toBeUndefined();
  });

  it("renames a tier and follows its references", () => {
    const out = edit(example, (d) => renameTier(d, "medium", "mid"));
    const v = parse(out);
    if (!v.ok) throw new Error("parse failed");
    expect(Object.keys(v.view.tiers)).toEqual(["small", "mid", "medium_think", "large"]);
    expect(v.view.profiles.bilanciato.default_tier).toBe("mid");
    expect(v.view.profiles.risparmio.rules![1].tier).toBe("mid");
    expect(out).toContain("medium_think: { model: claude-sonnet-5-5, effort: high }");
  });

  it("renames the default profile", () => {
    const out = edit(example, (d) => renameProfile(d, "bilanciato", "balanced"));
    expect(out).toContain("default_profile: balanced");
    expect(out).toContain("  balanced:\n    # honor | override | downgrade_only");
  });

  it("adds a tier in flow style", () => {
    const out = edit(example, (d) => addEntry(d, "tiers", "tiny", { model: "claude-haiku-5-5", effort: "low" }, true));
    expect(out).toContain("  tiny: { model: claude-haiku-5-5, effort: low }");
  });
});

describe("models", () => {
  it("renames a model, following tiers and fallback chains", () => {
    const out = edit(example, (d) => renameModel(d, "claude-sonnet-5-5", "claude-sonnet-x"));
    const v = parse(out);
    if (!v.ok) throw new Error("parse failed");
    expect(v.view.tiers.medium.model).toBe("claude-sonnet-x");
    expect(v.view.models["claude-haiku-5-5"].fallback_to).toEqual(["claude-sonnet-x"]);
    expect(v.view.models["claude-opus-5-5"].fallback_to).toEqual(["claude-sonnet-x"]);
    expect(out).toContain("  medium: { model: claude-sonnet-x }");
  });

  it("edits prices in flow style and removes empty lists", () => {
    let out = edit(example, (d) => setPrice(d, "claude-opus-5-5", "input", 3.5));
    expect(diff(example, out).added).toEqual(["    price: { input: 3.50, output: 20.00, cache_write: 5.00, cache_read: 0.20 }"]);
    out = edit(out, (d) => setPrice(d, "claude-opus-5-5", "above_tokens", 200000, true));
    expect(out).toContain("long_context: { above_tokens: 200000 }");
    out = edit(out, (d) => setList(d, ["models", "claude-opus-5-5", "fallback_to"], []));
    const v = parse(out);
    expect(v.ok && v.view.models["claude-opus-5-5"].fallback_to).toBeUndefined();
  });
});

describe("budgets", () => {
  it("adds a budget at the end of the file and edits it in place", () => {
    let out = edit(example, (d) =>
      addSeqItem(d, ["budgets"], { name: "opus-day", window: "day", limit: 20, warn_at: [0.5, 0.8] }, ["warn_at"]),
    );
    expect(out).toContain(
      "    default_tier: large\n\nbudgets:\n  - name: opus-day\n    window: day\n    limit: 20\n    warn_at: [ 0.5, 0.8 ]\n",
    );
    // The commented example at the end of the file is kept.
    expect(out).toContain("#   - name: tetto-mensile");
    out = edit(out, (d) => setScope(d, 0, "model", "claude-opus-5-5"));
    expect(out).toContain("    scope: { model: claude-opus-5-5 }");
    out = edit(out, (d) => setNumbers(d, ["budgets", 0, "warn_at"], []));
    expect(out).toContain("    warn_at: []");
    out = edit(out, (d) => setScope(d, 0, "model", undefined));
    const v = parse(out);
    expect(v.ok && v.view.budgets?.[0].scope).toBeUndefined();
    // Every original line is still there, in order.
    const lines = out.split("\n");
    let k = 0;
    for (const l of example.split("\n")) {
      k = lines.indexOf(l, k);
      expect(k).toBeGreaterThanOrEqual(0);
    }
  });
});

describe("parse", () => {
  it("reports syntax errors with a line", () => {
    const r = parse("profiles:\n  a: [\n");
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.line).toBeGreaterThan(0);
  });
});

describe("splice", () => {
  it("falls back to the normalized text when line counts differ", () => {
    expect(splice("a\nb", "a\nb\nc", "x")).toBe("x");
  });
});
