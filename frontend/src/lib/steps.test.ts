import { describe, expect, it } from "vitest";
import { foldAt, foldsOf } from "./steps";
import type { TranscriptPart } from "./transcript";

const text = (t: string): TranscriptPart =>
  ({ type: "text", text: t }) as TranscriptPart;
const think: TranscriptPart = {
  type: "reasoning",
  text: "hm",
} as TranscriptPart;
const tool = (toolName: string, input: unknown = {}): TranscriptPart =>
  ({
    type: "dynamic-tool",
    toolName,
    toolCallId: toolName + JSON.stringify(input),
    input,
    state: "output-available",
    output: "ok",
  }) as TranscriptPart;
const card: TranscriptPart = {
  type: "data-error",
  data: { text: "x" },
} as TranscriptPart;

const hidden = (parts: TranscriptPart[], live = false) => {
  const folds = foldsOf(parts, live);
  return parts.map((_, i) => !!foldAt(parts, folds, i));
};

describe("foldsOf", () => {
  it("folds each run of steps, keeping the remarks between them and cards", () => {
    const parts = [
      think,
      tool("bash"),
      text("checking"),
      tool("edit", { path: "a" }),
      tool("edit", { path: "a" }),
      card,
      tool("write", { path: "b" }),
      text("Done."),
    ];
    expect(foldsOf(parts).map((f) => f.summary)).toEqual(["Used 1 tool", "Edited 2 files"]);
    expect(hidden(parts)).toEqual([true, true, false, true, true, false, true, false]);
  });

  it("leaves text, a single step and thinking alone", () => {
    expect(foldsOf([text("hi")])).toEqual([]);
    expect(foldsOf([think, text("hi")])).toEqual([]);
    expect(foldsOf([tool("bash"), text("hi")])).toEqual([]);
    expect(foldsOf([think, think, text("hi")])).toEqual([]);
    // A turn that ended on its tool calls folds them too.
    expect(foldsOf([text("on it"), tool("a"), tool("b")]).map((f) => f.summary)).toEqual(["Used 2 tools"]);
  });

  it("while the turn goes on, folds all but the latest step of its last run", () => {
    const parts = [text("on it"), think, tool("a"), tool("b"), card, tool("c")];
    expect(foldsOf(parts, true).map((f) => f.summary)).toEqual(["Used 2 tools so far"]);
    expect(hidden(parts, true)).toEqual([false, true, true, true, false, false]);
    // From the second step on, so the fold's line is where the first step was.
    expect(foldsOf(parts.slice(0, 2), true)).toEqual([]);
    expect(hidden(parts.slice(0, 3), true)).toEqual([false, true, false]);
    // Once the agent says something, the whole run folds into that line.
    expect(hidden([...parts, text("done")], true)).toEqual([false, true, true, true, false, true, false]);
  });
});
