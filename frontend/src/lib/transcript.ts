// A chat's transcript as AI SDK `UIMessage`s, the shape Nuxt UI's chat components render.
//
// This is the only module coupled to the AI SDK's message types (type imports only: `ai` is
// never bundled). It is pure: the session items from the hub, the dialogs they opened, the
// user's messages the hub still holds (queued) and what is streaming in become one list of messages:
//
// - the user typing           → a `user` message with a `text` part;
// - any other delivery        → a `system` message with a `data-envelope` part (an event card);
// - one agent turn            → one `assistant` message: per LLM step a `reasoning` part
//   (thinking), a `text` part and its tool calls as `dynamic-tool` parts, each paired with its
//   result; a call that opened a dialog becomes a `data-dialog` part (the card replaces the
//   call); images a tool returned and files an agent sent a `data-files` part after the call (seen
//   with the call folded); a provider error a `data-error` part;
// - notes and compactions     → `system` messages with `data-note` / `data-compaction`;
// - queued messages           → `user` messages with `metadata.queued` (and their delivery id);
// - streaming text / thinking → appended to the running turn (or a new trailing message), until
//   the session has the entry it becomes (matched by pi's message timestamp, not by time).
//
// Message ids are entry ids (search hits and deliveries link to them); `metadata.key` is stable
// across the switch from the streamed to the persisted copy of a turn, so nothing re-mounts.

import type { ChatStatus, UIMessage } from "ai";
import type { Dialog, QueuedMessage, SessionItem } from "../generated";
import { attachedFiles, resultFiles, uploadRef, type FileRef, type SessionSource } from "./attachments";
import { envelopeOf, isUserMessage, type Envelope } from "./envelope";
import { linkedDialog } from "./events";

export interface MessageMeta {
  /** When the (last) item of the message happened (ISO), if known. */
  at: string | null;
  /** The delivery that put it into the session (the `?delivery=` jump target). */
  delivery?: string | null;
  /** Delivery time in the instance's local time, from the delivery header. */
  localTime?: string | null;
  /** After a long silence, e.g. `first message in 3 days`. */
  gap?: string | null;
  /** The model of the (last) step of an agent turn. */
  model?: string | null;
  /** What the agent turn cost, summed over its steps. */
  costUsd?: number | null;
  /**
   * Sent by the user, not in the session yet: held by the hub (`delivery` cancels it) or, when
   * handed over, a steer pi adds once its running tool calls are done.
   */
  queued?: Pick<QueuedMessage, "mode" | "handed_over" | "held">;
  /** Still being written (the live tail). */
  live?: boolean;
  /** Files sent with a message (by the user or an agent). */
  files?: FileRef[];
  /** Stable render key: an agent turn is keyed by the message before it. */
  key?: string;
}

/** The assistant message streaming in: its text and thinking so far, and pi's timestamp of it. */
export interface LiveMessage {
  text: string;
  thinking: string;
  /** `message.timestamp` of pi's `message_start`; the persisted entry carries the same. */
  ts: number | null;
  /** `message_end` arrived: complete, waiting for the session to have it. */
  ended: boolean;
}

export const noLive = (): LiveMessage => ({ text: "", thinking: "", ts: null, ended: false });

/** Whether the session already has the live message (so it is shown from there). */
export function persisted(items: SessionItem[], live: LiveMessage): boolean {
  return live.ts !== null && items.some((it) => it.kind === "assistant" && it.message_ts === live.ts);
}

export interface NoteData {
  from: string;
  provenance: string;
  kind: string;
  text: string;
  localTime: string | null;
  at: string | null;
}

export type TranscriptData = {
  envelope: { envelope: Envelope; at: string | null };
  dialog: Dialog;
  note: NoteData;
  compaction: { summary: string };
  session: { previous: string; summary: string; outstanding: string[]; state: string[] };
  error: { text: string };
  files: { files: FileRef[] };
};

export type TranscriptMessage = UIMessage<MessageMeta, TranscriptData>;
export type TranscriptPart = TranscriptMessage["parts"][number];
export type ToolPart = Extract<TranscriptPart, { type: "dynamic-tool" }>;

/** What is in flight besides the session. */
export interface InFlight {
  /** The user's messages the hub holds until the agent's turn ends. */
  queued: QueuedMessage[];
  /** The assistant message streaming in. */
  streaming: LiveMessage;
  /** The agent is working on a turn. */
  busy: boolean;
}

export interface TranscriptInput extends InFlight {
  items: SessionItem[];
  /** Dialogs to resolve the links of tool results against. */
  dialogs: Dialog[];
}

/** The messages of the session's own items. */
export interface SessionTranscript {
  messages: TranscriptMessage[];
  /** Tool results linking a dialog that is not in `dialogs` (older than the recent list). */
  unresolvedLinks: number;
  /** The message showing each session entry (a search hit links an entry id). */
  messageOf: Record<string, string>;
  /** The tool call (`toolCallId`) a search ref leads to: `<entry>#<call>`, or a result's entry. */
  toolOf: Record<string, string>;
}

export interface Transcript extends SessionTranscript {
  status: ChatStatus;
}

type ToolResult = Extract<SessionItem, { kind: "tool_result" }>;

/** The part showing a tool call (with its result, when there is one). */
export function toolPart(
  call: { id: string | null; name: string; arguments: unknown } | null,
  result: ToolResult | null,
  fallbackId: string,
): ToolPart {
  const base = {
    type: "dynamic-tool" as const,
    toolName: call?.name ?? result?.tool ?? "tool",
    toolCallId: call?.id ?? result?.tool_call_id ?? fallbackId,
    input: call?.arguments ?? null,
  };
  if (!result) return { ...base, state: "input-available" };
  if (result.is_error) return { ...base, state: "output-error", errorText: result.text };
  return { ...base, state: "output-available", output: result.text };
}

export function buildTranscript(input: TranscriptInput): Transcript {
  return withInFlight(sessionTranscript(input.items, input.dialogs), input.items, input);
}

/**
 * The messages of the session's items: they change only when the session is fetched again.
 * `source` (the chat and session file) locates the images tool results returned.
 */
export function sessionTranscript(items: SessionItem[], dialogs: Dialog[], source: SessionSource | null = null): SessionTranscript {
  const results = new Map<string, ToolResult>();
  for (const it of items) if (it.kind === "tool_result" && it.tool_call_id) results.set(it.tool_call_id, it);
  /** Results shown with their call (not on their own). */
  const paired = new Set<string>();
  for (const it of items) {
    if (it.kind !== "assistant") continue;
    for (const c of it.tool_calls) {
      const r = c.id ? results.get(c.id) : undefined;
      if (r) paired.add(r.id);
    }
  }

  const messages: TranscriptMessage[] = [];
  let unresolvedLinks = 0;
  const messageOf: Record<string, string> = {};
  const toolOf: Record<string, string> = {};
  /** The agent turn being collected (consecutive assistant items and their results). */
  let turn: TranscriptMessage | null = null;

  const endTurn = () => {
    turn = null;
  };
  const currentTurn = (it: SessionItem): TranscriptMessage => {
    if (!turn) {
      const key = `reply:${messages.at(-1)?.id ?? ""}`;
      turn = { id: it.id, role: "assistant", parts: [], metadata: { at: it.at, model: null, costUsd: null, key } };
      messages.push(turn);
    }
    return turn;
  };
  /** The part for a tool result: its dialog's card when it opened one, else the call. Files the
   * agent attached meanwhile go with the turn's reply (`turn`'s files, shown below it). */
  const resultParts = (turn: TranscriptMessage, call: Parameters<typeof toolPart>[0], r: ToolResult | null, id: string): TranscriptPart[] => {
    const meta = turn.metadata!;
    for (const f of r ? attachedFiles(r) : []) if (!meta.files?.some((o) => o.path === f.path)) (meta.files ??= []).push(f);
    if (r && (r.dialog_id || r.proposal_id)) {
      const d = linkedDialog(r, dialogs);
      if (d) return [{ type: "data-dialog", id: d.id, data: d }];
      unresolvedLinks++;
    }
    const files = r ? resultFiles(r, source) : [];
    return [toolPart(call, r, id), ...(files.length ? [{ type: "data-files" as const, data: { files } }] : [])];
  };

  for (const it of items) {
    switch (it.kind) {
      case "user": {
        endTurn();
        const env = envelopeOf(it);
        const files = it.files.length ? { files: it.files.map(uploadRef) } : {};
        if (env && !isUserMessage(env)) {
          messages.push({
            id: it.id,
            role: "system",
            parts: [{ type: "data-envelope", data: { envelope: env, at: it.at } }],
            metadata: { at: it.at, delivery: it.delivery ?? env.delivery, localTime: env.localTime, gap: env.gap, ...files },
          });
        } else {
          messages.push({
            id: it.id,
            role: "user",
            parts: [{ type: "text", text: (it.message_text ?? env?.body ?? it.text).trim() }],
            metadata: {
              at: it.at,
              delivery: it.delivery ?? env?.delivery ?? null,
              localTime: it.local_time ?? env?.localTime ?? null,
              gap: it.gap ?? env?.gap ?? null,
              ...files,
            },
          });
        }
        break;
      }
      case "assistant": {
        const m = currentTurn(it);
        const meta = m.metadata!;
        meta.at = it.at ?? meta.at;
        meta.model = it.model ?? meta.model;
        if (it.cost_usd !== null) meta.costUsd = (meta.costUsd ?? 0) + it.cost_usd;
        if (it.thinking.trim()) m.parts.push({ type: "reasoning", text: it.thinking, state: "done" });
        if (it.text.trim()) m.parts.push({ type: "text", text: it.text, state: "done" });
        it.tool_calls.forEach((c, i) => {
          const r = c.id ? (results.get(c.id) ?? null) : null;
          // Search refs of the call (`<entry>#<call>`) and of its result lead to this call.
          const call = c.id ?? `${it.id}:${i}`;
          for (const ref of [`${it.id}#${c.id ?? i}`, ...(r ? [r.id] : [])]) {
            messageOf[ref] = m.id;
            toolOf[ref] = call;
          }
          m.parts.push(...resultParts(m, c, r, call));
        });
        if (it.error) m.parts.push({ type: "data-error", data: { text: it.error } });
        break;
      }
      case "tool_result": {
        if (paired.has(it.id)) break;
        // A result without its call (e.g. the call was compacted away).
        const t = currentTurn(it);
        t.parts.push(...resultParts(t, null, it, it.id));
        break;
      }
      case "note":
        endTurn();
        messages.push({
          id: it.id,
          role: "system",
          parts: [
            {
              type: "data-note",
              data: {
                from: it.from,
                provenance: it.provenance,
                kind: it.event_kind,
                text: it.text.trim(),
                localTime: it.local_time,
                at: it.at,
              },
            },
          ],
          metadata: { at: it.at, delivery: it.delivery, localTime: it.local_time, gap: it.gap },
        });
        break;
      case "session_started":
        endTurn();
        messages.push({
          id: it.id,
          role: "system",
          parts: [
            {
              type: "data-session",
              data: { previous: it.previous, summary: it.summary, outstanding: it.outstanding, state: it.state },
            },
          ],
          metadata: { at: it.at },
        });
        break;
      case "compaction":
        endTurn();
        messages.push({
          id: it.id,
          role: "system",
          parts: [{ type: "data-compaction", data: { summary: it.summary } }],
          metadata: { at: it.at },
        });
        break;
    }
    // Every kind adds to the last message, except a result shown with its call (mapped above).
    if (!paired.has(it.id)) messageOf[it.id] = messages.at(-1)!.id;
  }
  return { messages, unresolvedLinks, messageOf, toolOf };
}

/**
 * The session's messages followed by what is in flight: the live tail and the queued messages.
 * The session's message objects are shared (a continued turn is copied), so a streamed chunk
 * re-renders only the message it changes, not the whole chat.
 */
export function withInFlight(session: SessionTranscript, items: SessionItem[], input: InFlight): Transcript {
  const messages = [...session.messages];
  // The live tail, until the session has it: continue the running turn, or start one.
  const live = input.streaming;
  const streaming = (live.text !== "" || live.thinking !== "") && !persisted(items, live);
  if (streaming) {
    const last = messages.at(-1);
    let m: TranscriptMessage;
    if (last?.role === "assistant") {
      m = { ...last, parts: [...last.parts] };
      messages[messages.length - 1] = m;
    } else {
      m = { id: "live", role: "assistant", parts: [], metadata: { at: null, key: `reply:${last?.id ?? ""}` } };
      messages.push(m);
    }
    m.metadata = { ...m.metadata!, live: !live.ended };
    const done = live.ended || live.text !== "";
    if (live.thinking) m.parts.push({ type: "reasoning", text: live.thinking, state: done ? "done" : "streaming" });
    if (live.text) m.parts.push({ type: "text", text: live.text, state: live.ended ? "done" : "streaming" });
  }

  for (const q of input.queued) {
    messages.push({
      id: `queued:${q.delivery}`,
      role: "user",
      parts: [{ type: "text", text: q.text }],
      metadata: { at: q.at, queued: { mode: q.mode, handed_over: q.handed_over, held: q.held }, delivery: q.delivery },
    });
  }

  const status: ChatStatus = streaming && !live.ended ? "streaming" : input.busy ? "submitted" : "ready";
  return { ...session, messages, status };
}

/** Whether a tool call is still running (no result yet, while the agent works). */
export function toolRunning(part: ToolPart, busy: boolean): boolean {
  return busy && (part.state === "input-available" || part.state === "input-streaming");
}
