// The botler pi extension. Loaded into every agent session by the hub (read-only mount).
//
// The hub delivers events as prompts of the form `botler:delivery {json}`. This extension turns
// them into readable user turns with a provenance header, and drops deliveries it has already
// seen: the hub delivers at least once, so a crash between "pi accepted it" and "the hub recorded
// it" re-sends the same delivery id. Seen ids are stored in the session itself (custom entries),
// so dedup survives restarts and follows the session's branch.
//
// A `quiet` delivery (e.g. "thanks, no reply needed" from another agent) is a note: it is added
// to the session as a custom message without starting a turn (appended after the current turn
// if one is running), so the agent reads it with whatever wakes it next.
//
// Hub tools come from the hub's MCP server (see mcp.json). Python tools from the monorepo's
// `tools/` are registered here: the hub renders the ones this agent is granted into
// /botler/agent-dir/tools.json (entries of tools.manifest.json). The agent image has them, with
// their dependencies, installed in /opt/botler/tools-venv; each call runs
// `python -m botler.tools call <name>` with that venv's Python and installs nothing.
//
// MCP servers of granted services (/botler/agent-dir/mcp-services.json) are registered here, not
// in pi's mcp.json: pi gives up on a configured server it cannot reach as the session starts (the
// service restarting just then) and never tries it again. A registered server that offers no tools
// is registered again at the next turn (at most every RETRY_MCP_MS), which makes pi connect anew.
//
// Hub ops after which the turn is over (ask_user, propose_change, ...) are registered here too,
// from /botler/agent-dir/turn-tools.json (rendered by the hub from its op specs): MCP results
// cannot end a turn, these return `terminate: true` so no model call follows. The hub hides
// their MCP duplicates.

import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";

import type { Model } from "@earendil-works/pi-ai";
import { compact, type ExtensionAPI } from "@earendil-works/pi-coding-agent";

import type { DeliveryEnvelope as Envelope, McpService, ToolDecl, TurnTool } from "./generated/index.js";

// pi's update prompt keeps everything the previous summary held, so a long-running chat's summary
// only grows (the apartment curator's reached 100k characters, about as large as the threshold
// itself, and it compacted every few calls). Compactions here run pi's own summarizer with a
// budget that makes it drop what is done and stale.
const SUMMARY_BUDGET =
  "Keep the whole summary under 1,500 words. Drop finished work that no longer matters, superseded " +
  "decisions and details the agent can look up again (files, memory, tools); keep open tasks, the " +
  "user's preferences and anything needed to continue.";

// The hub's `--thinking` is a ceiling. pi moves a level the model lacks up to the next one it has
// (DeepSeek V4.1 offers low, high and max: "medium" ran as "high"); this moves it down instead.
const LEVELS = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;
type Level = (typeof LEVELS)[number];

function thinkingCeiling(): Level | undefined {
  const i = process.argv.indexOf("--thinking");
  const level = i < 0 ? undefined : process.argv[i + 1];
  return LEVELS.find((l) => l === level);
}

// pi reads its compaction threshold once, at start. The hub rewrites settings.json when the user
// changes a chat's context size; a threshold compaction below the current one is cancelled, so
// a running chat follows the new size without a restart.
const SETTINGS_FILE = "/botler/agent-dir/settings.json";

const MODELS_FILE = "/botler/agent-dir/models.json";

/** The fields of a model the hub sets in `models.json` `modelOverrides` (from OpenRouter's catalog). */
type ModelOverride = Partial<Pick<Model<string>, "contextWindow" | "maxTokens" | "input">> & {
  cost?: Partial<Model<string>["cost"]>;
};
type ModelsFile = { providers?: Record<string, { modelOverrides?: Record<string, ModelOverride> }> };

/**
 * `model` with the hub's override for it, if that changes anything. pi applies `modelOverrides`
 * only to models it knows; for any other id it copies the provider's default model, window and
 * prices included. Qwen4 35B, unknown to pi 1.4, got a 262k window that way while the hub set
 * compaction for its 1M one: the threshold came out negative, so the chat compacted after every
 * model call, and its costs were counted at the default model's prices.
 */
export function withOverride(model: Model<string>, override: ModelOverride | undefined): Model<string> | undefined {
  if (!override) return undefined;
  const merged = { ...model, ...override, cost: { ...model.cost, ...override.cost } };
  const fields = (m: Model<string>) => JSON.stringify([m.contextWindow, m.maxTokens, m.input, m.cost]);
  return fields(merged) === fields(model) ? undefined : merged;
}

const TOOLS_FILE = "/botler/agent-dir/tools.json";
const TURN_TOOLS_FILE = "/botler/agent-dir/turn-tools.json";
const MCP_SERVICES_FILE = "/botler/agent-dir/mcp-services.json";
const RETRY_MCP_MS = 15_000;
const TOOLS_PYTHON = "/opt/botler/tools-venv/bin/python";
const TOOL_TIMEOUT_MS = 300_000;
const MAX_OUTPUT = 50_000;

/** Model APIs accept `[A-Za-z0-9_-]{1,64}`; manifest names are dotted (`weather.forecast`). */
export function piToolName(name: string): string {
  return name.replace(/[^A-Za-z0-9_-]/g, "_").slice(0, 64);
}

function loadJson<T>(path: string, empty: T): T {
  let text: string;
  try {
    text = readFileSync(path, "utf8");
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code === "ENOENT") return empty; // nothing granted
    throw e;
  }
  return JSON.parse(text) as T;
}

/** Call hub op `name` (`POST /api/v1/ops/{name}`, as the Python SDK does); throws on failure. */
export async function callOp(name: string, args: unknown, signal?: AbortSignal): Promise<unknown> {
  const url = process.env.BOTLER_URL;
  const token = process.env.BOTLER_TOKEN;
  if (!url || !token) throw new Error(`cannot call ${name}: BOTLER_URL or BOTLER_TOKEN is not set`);
  const resp = await fetch(`${url.replace(/\/$/, "")}/api/v1/ops/${name}`, {
    method: "POST",
    headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
    body: JSON.stringify(args ?? {}),
    signal,
  });
  const raw = await resp.text();
  if (!resp.ok) {
    let message = raw || resp.statusText;
    try {
      message = String((JSON.parse(raw) as { error?: unknown }).error ?? message);
    } catch {
      // not JSON: keep the raw body
    }
    throw new Error(`${name} failed (${resp.status}): ${message}`);
  }
  return raw ? JSON.parse(raw) : null;
}

/** Run one tool call in a subprocess: JSON args on stdin, `{ok, result | error}` on stdout. */
export function runTool(name: string, args: unknown, signal?: AbortSignal): Promise<unknown> {
  // -P: the working directory is not on sys.path, so nothing there shadows the tools' modules.
  const argv = ["-P", "-m", "botler.tools", "call", name, "--manifest", TOOLS_FILE];
  return new Promise((resolve, reject) => {
    const child = spawn(TOOLS_PYTHON, argv, {
      cwd: "/",
      env: { ...process.env, PYTHONDONTWRITEBYTECODE: "1" },
      timeout: TOOL_TIMEOUT_MS,
      signal,
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d: Buffer) => (stdout += d.toString()));
    child.stderr.on("data", (d: Buffer) => (stderr += d.toString()));
    child.on("error", (e: NodeJS.ErrnoException) =>
      reject(
        e.code === "ENOENT"
          ? new Error(`tool ${name}: this agent image has no ${TOOLS_PYTHON}; its Dockerfile must install the tools (see the template's images/agent/Dockerfile)`)
          : e,
      ),
    );
    child.on("close", (code, sig) => {
      const tail = stderr.slice(-2000);
      const last = stdout.trim().split("\n").pop() ?? "";
      let reply: { ok?: boolean; result?: unknown; error?: { type?: string; message?: string } };
      try {
        reply = JSON.parse(last);
      } catch {
        const why = sig ? `killed by ${sig} (timeout ${TOOL_TIMEOUT_MS / 1000}s?)` : `exit code ${code}`;
        reject(new Error(`tool ${name} failed (${why}) without a result.\n${tail}`));
        return;
      }
      if (reply.ok) resolve(reply.result);
      else reject(new Error(`${reply.error?.type ?? "Error"}: ${reply.error?.message ?? "unknown"}\n${tail}`));
    });
    child.stdin.end(JSON.stringify(args ?? {}));
  });
}

function toText(result: unknown): string {
  const text = typeof result === "string" ? result : JSON.stringify(result, null, 2);
  return text.length > MAX_OUTPUT ? `${text.slice(0, MAX_OUTPUT)}\n[truncated ${text.length - MAX_OUTPUT} characters]` : text;
}

const PREFIX = "botler:delivery ";
const SEEN = "botler.delivered";
const NOTE = "botler.note";
/** Written after navigating the session tree: the leaf is the last entry, so this pins it. */
const NAV = "botler.nav";

function parse(text: string): Envelope | undefined {
  if (!text.startsWith(PREFIX)) return undefined;
  try {
    const env = JSON.parse(text.slice(PREFIX.length)) as Envelope;
    return typeof env.id === "string" && typeof env.body === "string" ? env : undefined;
  } catch {
    return undefined;
  }
}

// Earlier turns' thinking is not sent again: pi replays it with every call, so it stayed in the
// context until compaction (about half of the curator's context growth). The turn still running,
// from the last user message, keeps it, as reasoning models need while they call tools; like
// Anthropic's and DeepSeek's own APIs. The prefix up to the previous turn stays cached, the
// previous turn is read once more without its thinking.
type Message = { role: string; content?: unknown };

export function withoutOldThinking<M extends Message>(messages: M[]): M[] {
  let current = messages.length;
  while (current > 0 && messages[current - 1]!.role !== "user") current--;
  current = Math.max(current - 1, 0);
  return messages.map((m, i) => {
    if (i >= current || m.role !== "assistant" || !Array.isArray(m.content)) return m;
    const parts = m.content as { type?: string; thoughtSignature?: string }[];
    if (!parts.some((p) => p.type === "thinking" || p.thoughtSignature)) return m;
    const content = parts
      .filter((p) => p.type !== "thinking")
      .map((p) => (p.thoughtSignature ? { ...p, thoughtSignature: undefined } : p));
    return { ...m, content };
  });
}

/** A reply that ended with neither text nor a tool call (the hub's `unanswered`). */
export function thinkingOnly(m: { stopReason?: string; content?: unknown }): boolean {
  if (m.stopReason !== "stop" && m.stopReason !== "length") return false;
  const parts = Array.isArray(m.content) ? (m.content as { type?: string; text?: string }[]) : [];
  return !parts.some((p) => p.type === "toolCall" || (p.type === "text" && !!p.text?.trim()));
}

export function header(env: Envelope): string {
  const when = env.at ? `${env.at}${env.gap ? ` (${env.gap})` : ""} | ` : "";
  return `[${when}from ${env.from} | provenance: ${env.provenance} | ${env.kind} | delivery ${env.id} | event ${env.event}]`;
}

export default function botler(pi: ExtensionAPI) {
  let seen = new Set<string>();
  /** Deliveries passed to pi whose message is not in the session yet. */
  const unsaved = new Map<string, Envelope>();
  const registered = new Set<string>();

  const services = Object.entries(loadJson<Record<string, McpService>>(MCP_SERVICES_FILE, {}));
  const attempts = new Map<string, { at: number; n: number }>();
  const connect = (name: string, url: string) => {
    const n = (attempts.get(name)?.n ?? 0) + 1;
    attempts.set(name, { at: Date.now(), n });
    // pi connects a server again only when its config changed, so each attempt is numbered.
    pi.registerMcpServer(name, n === 1 ? { url } : { url, headers: { "X-Botler-Attempt": String(n) } });
  };
  for (const [name, { url }] of services) connect(name, url);
  pi.on("turn_start", async () => {
    const tools = pi.getAllTools();
    for (const [name, { url }] of services) {
      const namespace = `mcp__${name.replace(/-/g, "_")}`;
      const offered = tools.some((t) => t.namespace?.name === namespace && t.exposure !== "hidden");
      if (!offered && Date.now() - (attempts.get(name)?.at ?? 0) >= RETRY_MCP_MS) connect(name, url);
    }
  });

  // Session tree commands, sent by the hub only while pi is idle (navigating throws mid-turn).
  pi.registerCommand("botler-goto", {
    description: "botler: continue this conversation from an earlier entry",
    handler: async (args, ctx) => {
      const target = args.trim();
      const { cancelled } = await ctx.navigateTree(target);
      if (!cancelled) pi.appendEntry(NAV, { target });
    },
  });
  pi.registerCommand("botler-label", {
    description: "botler: label an entry of this conversation (no label: remove it)",
    handler: async (args) => {
      const [target = "", ...words] = args.trim().split(/\s+/);
      pi.setLabel(target, words.join(" ") || undefined);
    },
  });

  const capThinking = (model: { reasoning?: boolean; thinkingLevelMap?: Partial<Record<Level, string | null>> } | undefined) => {
    const ceiling = thinkingCeiling();
    if (!ceiling || !model?.reasoning || LEVELS.indexOf(pi.getThinkingLevel()) <= LEVELS.indexOf(ceiling)) return;
    const map = model.thinkingLevelMap ?? {};
    const offered = (l: Level) => map[l] !== null && (l !== "xhigh" && l !== "max" ? true : map[l] !== undefined);
    const below = LEVELS.slice(0, LEVELS.indexOf(ceiling) + 1).reverse().find(offered);
    if (below) pi.setThinkingLevel(below);
  };
  // A reply of thinking only (the hub fails such a turn and retries it) is a model caught in its
  // reasoning: DeepSeek V4.1 Flash repeated a name ("phd, phd, ...") on every retry. The next
  // attempt runs without thinking, so it answers; the turn after gets its level back.
  let unthinking = false;
  pi.on("agent_start", async (_event, ctx) => {
    const replies = ctx.sessionManager
      .getBranch()
      .flatMap((e) => (e.type === "message" && e.message.role === "assistant" ? [e.message] : []));
    const last = replies[replies.length - 1];
    if (last && thinkingOnly(last as { stopReason?: string; content?: unknown })) {
      unthinking = true;
      pi.setThinkingLevel("off");
      return;
    }
    if (unthinking) {
      unthinking = false;
      const ceiling = thinkingCeiling();
      if (ceiling) pi.setThinkingLevel(ceiling);
    }
    capThinking(ctx.model);
  });
  pi.on("context", async (event) => ({ messages: withoutOldThinking(event.messages) }));

  // pi.setModel emits model_select again, with the override applied: that one changes nothing.
  const applyOverride = async (model: Model<string> | undefined) => {
    if (!model) return;
    const providers = loadJson<ModelsFile>(MODELS_FILE, {}).providers;
    const fixed = withOverride(model, providers?.[model.provider]?.modelOverrides?.[model.id]);
    if (fixed) await pi.setModel(fixed);
  };
  pi.on("model_select", async (event) => applyOverride(event.model));

  pi.on("session_start", async (_event, ctx) => {
    await applyOverride(ctx.model);
    capThinking(ctx.model);
    for (const op of loadJson<TurnTool[]>(TURN_TOOLS_FILE, [])) {
      if (registered.has(op.name)) continue;
      registered.add(op.name);
      pi.registerTool({
        name: op.name,
        label: op.name,
        description: `${op.description}\n\nOn success this ends your turn: say anything else in the same reply, before the call.`,
        parameters: op.parameters as never,
        // Ending the turn only works when the model calls it, not from a codemode script.
        exposure: "model-only",
        async execute(_id, params, signal) {
          const result = await callOp(op.name, params, signal);
          return { content: [{ type: "text", text: toText(result) }], details: undefined, terminate: true };
        },
      });
    }
    for (const t of loadJson<ToolDecl[]>(TOOLS_FILE, [])) {
      const name = piToolName(t.name);
      if (registered.has(name)) continue;
      registered.add(name);
      const effects = t.effects.length ? `\n\nEffects: ${t.effects.join(", ")}.` : "";
      pi.registerTool({
        name,
        label: t.name,
        description: `${t.description}${effects}`,
        // Plain JSON Schema, as pi's own MCP tools pass it.
        parameters: t.parameters as never,
        async execute(_id, params, signal) {
          const result = await runTool(t.name, params, signal);
          return { content: [{ type: "text", text: toText(result) }], details: undefined };
        },
      });
    }
    seen = new Set();
    for (const entry of ctx.sessionManager.getBranch()) {
      if (entry.type === "custom" && entry.customType === SEEN) {
        const id = (entry.data as { id?: unknown } | undefined)?.id;
        if (typeof id === "string") seen.add(id);
      }
    }
  });

  pi.on("input", async (event) => {
    const env = parse(event.text);
    if (!env) {
      if (event.text.startsWith(PREFIX)) {
        // Malformed envelope: show it rather than lose it.
        return { action: "transform", text: `[botler: malformed delivery]\n${event.text}` };
      }
      return { action: "continue" };
    }
    if (seen.has(env.id)) return { action: "handled" };
    seen.add(env.id);
    if (env.quiet) {
      pi.appendEntry(SEEN, { id: env.id, event: env.event, from: env.from });
      pi.sendMessage(
        { customType: NOTE, content: `${header(env)}\n(note: delivered without waking you; no reply needed)\n${env.body}`, display: true },
        { triggerTurn: false },
      );
      return { action: "handled" };
    }
    // Recorded once the message is in the session: pi may compact first, and a container stopped
    // meanwhile must get the delivery again instead of dropping it as one it has seen.
    unsaved.set(env.id, env);
    return { action: "transform", text: `${header(env)}\n${env.body}`, images: event.images };
  });

  pi.on("message_end", async (event) => {
    if (event.message.role !== "user" || unsaved.size === 0) return;
    const content = event.message.content;
    const text = typeof content === "string" ? content : content.map((c) => (c.type === "text" ? c.text : "")).join("");
    for (const [id, env] of unsaved) {
      if (text.includes(`| delivery ${id} |`)) {
        unsaved.delete(id);
        pi.appendEntry(SEEN, { id, event: env.event, from: env.from });
      }
    }
  });

  pi.on("session_before_compact", async (event, ctx) => {
    if (!ctx.model) return;
    const reserve = loadJson<{ compaction?: { reserveTokens?: number } }>(SETTINGS_FILE, {}).compaction?.reserveTokens;
    if (event.reason === "threshold" && reserve !== undefined && event.preparation.tokensBefore < ctx.model.contextWindow - reserve) {
      return { cancel: true };
    }
    const auth = await ctx.modelRegistry.getApiKeyAndHeaders(ctx.model);
    if (!auth.ok) throw new Error(`no credentials for ${ctx.model.id}`);
    const focus = event.customInstructions ? `${event.customInstructions}\n\n${SUMMARY_BUDGET}` : SUMMARY_BUDGET;
    const compaction = await compact(
      event.preparation,
      ctx.model,
      auth.apiKey,
      auth.headers && Object.fromEntries(Object.entries(auth.headers).filter((h): h is [string, string] => h[1] != null)),
      focus,
      event.signal,
      pi.getThinkingLevel(),
      undefined,
      auth.env,
    );
    return { compaction };
  });
}
