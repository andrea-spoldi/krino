import { onCleanup, onMount } from "solid-js";
import { basicSetup, EditorView } from "codemirror";
import { yaml } from "@codemirror/lang-yaml";
import { lintGutter, setDiagnostics, type Diagnostic } from "@codemirror/lint";
import { oneDark } from "@codemirror/theme-one-dark";
import { Compartment, EditorState } from "@codemirror/state";

export type EditorHandle = {
  /** Replaces the whole document (e.g. after reverting or an external change). */
  setText: (text: string) => void;
  /** Marks a problem on a 1-based line, or clears the markers. */
  setProblem: (problem: { line: number | null; message: string } | null) => void;
};

type Props = {
  initial: string;
  onChange: (text: string) => void;
  ref: (h: EditorHandle) => void;
};

/** CodeMirror 6 with YAML highlighting, a lint gutter and system light/dark theme. */
export default function YamlEditor(props: Props) {
  let host!: HTMLDivElement;
  let view: EditorView | undefined;
  const theme = new Compartment();
  const dark = window.matchMedia("(prefers-color-scheme: dark)");

  onMount(() => {
    view = new EditorView({
      parent: host,
      state: EditorState.create({
        doc: props.initial,
        extensions: [
          basicSetup,
          yaml(),
          lintGutter(),
          EditorState.tabSize.of(2),
          theme.of(dark.matches ? oneDark : []),
          EditorView.updateListener.of((u) => {
            if (u.docChanged) props.onChange(u.state.doc.toString());
          }),
        ],
      }),
    });
    const onScheme = () => view?.dispatch({ effects: theme.reconfigure(dark.matches ? oneDark : []) });
    dark.addEventListener("change", onScheme);
    onCleanup(() => {
      dark.removeEventListener("change", onScheme);
      view?.destroy();
    });

    props.ref({
      setText: (text) => {
        if (!view || view.state.doc.toString() === text) return;
        view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: text } });
      },
      setProblem: (p) => {
        if (!view) return;
        const doc = view.state.doc;
        const diags: Diagnostic[] = [];
        if (p) {
          const line = doc.line(Math.min(Math.max(p.line ?? 1, 1), doc.lines));
          diags.push({ from: line.from, to: Math.max(line.to, line.from), severity: "error", message: p.message });
        }
        view.dispatch(setDiagnostics(view.state, diags));
      },
    });
  });

  return <div class="yaml-editor" ref={host} />;
}
