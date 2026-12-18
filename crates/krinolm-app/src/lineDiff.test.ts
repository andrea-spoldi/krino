import { describe, expect, it } from "vitest";
import { lineDiff } from "./lineDiff";

describe("lineDiff", () => {
  it("reports nothing for identical text", () => {
    expect(lineDiff("a\nb", "a\nb")).toEqual({ added: 0, removed: 0, hunks: [] });
  });

  it("groups changes with context and line numbers", () => {
    const before = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"].join("\n");
    const after = ["1", "2", "three", "4", "5", "6", "7", "8", "9", "10", "11"].join("\n");
    const d = lineDiff(before, after, 1);
    expect([d.added, d.removed]).toEqual([2, 1]);
    expect(d.hunks).toHaveLength(2);
    expect(d.hunks[0].lines.map((l) => `${l.kind}:${l.text}`)).toEqual(["same:2", "del:3", "add:three", "same:4"]);
    expect(d.hunks[1].lines.map((l) => `${l.kind}:${l.text}`)).toEqual(["same:10", "add:11"]);
    expect(d.hunks[0].lines[1].oldNo).toBe(3);
    expect(d.hunks[0].lines[2].newNo).toBe(3);
  });
});
