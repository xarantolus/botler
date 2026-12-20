// How an agent turn folds: each run of thinking and tool calls (cards between them do not split
// it; a remark of the agent ends it) becomes one line, "Used 3 tools, edited 2 files", with what
// it says between runs and its cards in the flow. A run that is one step is that step's own line.
// While a run goes on, everything but its latest step is folded from the second step on, so the
// fold's line stays where it is and the latest step below it is the only thing that changes.

import type { TranscriptPart } from "./transcript";

const STEPS = new Set(["reasoning", "dynamic-tool"]);
const EDITS = /^(write|edit|write_file|edit_file|patch|apply_patch)$/;

export interface Fold {
  /** The run's parts: `start` up to, not including, `end`. */
  start: number;
  end: number;
  summary: string;
}

const plural = (n: number, one: string, many = `${one}s`) =>
  `${n} ${n === 1 ? one : many}`;

function summary(steps: TranscriptPart[]): string {
  const files = new Set<string>();
  let tools = 0;
  for (const p of steps) {
    if (p.type !== "dynamic-tool") continue;
    const input = (p.input ?? {}) as Record<string, unknown>;
    const path = input.path ?? input.file_path ?? input.file;
    if (EDITS.test(p.toolName) && typeof path === "string") files.add(path);
    else tools += 1;
  }
  const said = [
    tools && `used ${plural(tools, "tool")}`,
    files.size && `edited ${plural(files.size, "file")}`,
  ].filter(Boolean);
  const s = said.length ? said.join(", ") : "thought it over";
  return s[0]!.toUpperCase() + s.slice(1);
}

/** The folds of a turn's parts. `live`: the turn is still going, so its last run is too. */
export function foldsOf(parts: TranscriptPart[], live = false): Fold[] {
  const folds: Fold[] = [];
  /** The step parts of the run being collected. */
  let steps: number[] = [];
  const close = (end: number) => {
    const run = steps.map((k) => parts[k]!);
    if (steps.length > 1 && run.some((r) => r.type === "dynamic-tool")) {
      folds.push({ start: steps[0]!, end, summary: summary(run) });
    }
    steps = [];
  };
  parts.forEach((p, i) => {
    if (STEPS.has(p.type)) steps.push(i);
    else if (p.type === "text") close(i);
  });
  if (live && steps.length > 1) {
    const latest = steps.pop()!;
    folds.push({ start: steps[0]!, end: latest, summary: `${summary(steps.map((k) => parts[k]!))} so far` });
  } else close(parts.length);
  return folds;
}

/** The fold part `i` is in (cards inside a run are not). */
export function foldAt(
  parts: TranscriptPart[],
  folds: Fold[],
  i: number,
): Fold | undefined {
  if (!STEPS.has(parts[i]!.type)) return undefined;
  return folds.find((f) => f.start <= i && i < f.end);
}
