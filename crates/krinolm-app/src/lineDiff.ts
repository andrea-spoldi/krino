// Line diff for showing what an import would change (config files are small:
// a plain LCS table is fine).

export type DiffLine = { kind: "same" | "add" | "del"; text: string; oldNo?: number; newNo?: number };
export type Hunk = { lines: DiffLine[] };
export type Diff = { added: number; removed: number; hunks: Hunk[] };

export function lineDiff(before: string, after: string, context = 2): Diff {
  const a = before.split("\n");
  const b = after.split("\n");
  const n = a.length;
  const m = b.length;
  const lcs: Uint32Array[] = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
  for (let i = n - 1; i >= 0; i--)
    for (let j = m - 1; j >= 0; j--)
      lcs[i][j] = a[i] === b[j] ? lcs[i + 1][j + 1] + 1 : Math.max(lcs[i + 1][j], lcs[i][j + 1]);

  const all: DiffLine[] = [];
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    if (i < n && j < m && a[i] === b[j]) {
      all.push({ kind: "same", text: a[i], oldNo: i + 1, newNo: j + 1 });
      i++;
      j++;
    } else if (i < n && (j >= m || lcs[i + 1][j] >= lcs[i][j + 1])) {
      all.push({ kind: "del", text: a[i], oldNo: i + 1 });
      i++;
    } else {
      all.push({ kind: "add", text: b[j], newNo: j + 1 });
      j++;
    }
  }

  // Keep changed lines plus `context` unchanged lines around them.
  const keep = all.map(() => false);
  all.forEach((l, k) => {
    if (l.kind === "same") return;
    for (let x = Math.max(0, k - context); x <= Math.min(all.length - 1, k + context); x++) keep[x] = true;
  });
  const hunks: Hunk[] = [];
  let cur: DiffLine[] | null = null;
  all.forEach((l, k) => {
    if (keep[k]) {
      if (!cur) hunks.push({ lines: (cur = []) });
      cur.push(l);
    } else cur = null;
  });
  return {
    added: all.filter((l) => l.kind === "add").length,
    removed: all.filter((l) => l.kind === "del").length,
    hunks,
  };
}
