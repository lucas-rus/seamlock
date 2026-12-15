// Seamlock adapter for OpenCode (plugin format of OpenCode 2.x).
//
// Forwards completed tool calls directly to the Seamlock daemon over local TCP
// (zero subprocess forks per tool call). Any actionable coordination notice the
// daemon returns is appended to the tool result so the model sees it cleanly.
//
// The plugin reads its settings from `seamlock.json` in the parent directory
// (the agent's OPENCODE_CONFIG_DIR). The finish gate is driven by `seamlock run`.

import { createConnection } from "node:net";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";

let settings = null;
try {
  settings = JSON.parse(readFileSync(new URL("../seamlock.json", import.meta.url), "utf8"));
} catch {
  settings = null;
}

// OpenCode tool name -> Claude Code tool name understood by the daemon.
const TOOLS = {
  read: "Read",
  grep: "Grep",
  edit: "Edit",
  write: "Write",
  patch: "Edit",
  multiedit: "MultiEdit",
  bash: "Bash",
  shell: "Bash",
  execute: "Bash",
};

const WRITE_TOOLS = new Set(["edit", "write", "patch", "multiedit"]);
// Dedup write-time hard blocks per file so an informed retry always succeeds.
const warnedBeforeWrite = new Set();

// Hard-block in execute.before ONLY on irreversible file-level hazards;
// soft contract/region advisories must never abort a valid edit mid-stream.
const HARD_PREWRITE_MARKERS = [
  "was deleted by",
  "was already created by",
  "is currently locked by",
];

function toolInput(tool, input) {
  const raw = input?.filePath ?? input?.file_path ?? input?.path;
  const out = {};
  if (typeof raw === "string") out.file_path = isAbsolute(raw) ? raw : join(settings.worktree, raw);
  if (typeof input?.pattern === "string") out.pattern = input.pattern;
  else if (typeof input?.query === "string") out.pattern = input.query;
  if (Number.isInteger(input?.offset)) out.offset = input.offset;
  if (Number.isInteger(input?.limit)) out.limit = input.limit;
  if (typeof input?.command === "string") out.command = input.command;
  const oldStr = input?.oldString ?? input?.old_string;
  if (typeof oldStr === "string") out.old_string = oldStr;
  return out;
}

function parseAddr(addr) {
  if (typeof addr !== "string") return null;
  const i = addr.lastIndexOf(":");
  if (i <= 0) return null;
  const host = addr.slice(0, i).replace(/^\[|\]$/g, "");
  const port = Number(addr.slice(i + 1));
  return Number.isInteger(port) && port > 0 ? { host, port } : null;
}

// Direct local TCP IPC to Seamlock's daemon (same newline-delimited JSON
// protocol as `seamlock hook`, <1ms latency, zero process spawns).
function notify(event, hookEvent = "PostToolUse", timeout = 120000) {
  const tool = TOOLS[event.tool];
  if (!tool) return Promise.resolve(null);
  const ep = parseAddr(settings?.addr);
  if (!ep) return Promise.resolve(null);
  const payload = {
    agent: settings.agent,
    event: hookEvent,
    input: { session_id: event.sessionID, tool_name: tool, tool_input: toolInput(tool, event.input) },
    token: process.env.SEAMLOCK_AUTH_TOKEN ?? null,
  };
  return new Promise((resolve) => {
    let settled = false;
    const done = (val) => {
      if (!settled) {
        settled = true;
        resolve(val);
      }
    };
    const sock = createConnection(ep.port, ep.host);
    sock.setEncoding("utf8");
    sock.setTimeout(timeout, () => {
      sock.destroy();
      done(null);
    });
    let buf = "";
    sock.on("connect", () => {
      sock.write(`${JSON.stringify(payload)}\n`);
    });
    sock.on("data", (chunk) => {
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        const line = buf.slice(0, nl).trim();
        sock.destroy();
        try {
          const resp = JSON.parse(line);
          const stdout = resp?.stdout ?? "";
          if (!stdout) return done(null);
          const inner = JSON.parse(stdout);
          done(inner?.hookSpecificOutput?.additionalContext ?? null);
        } catch {
          done(null);
        }
      }
    });
    sock.on("error", () => done(null));
    sock.on("close", () => done(null));
  });
}

// Signal-preserving output compaction (settings.trim):
// - Never blind-truncate ordinary shell file reads (`cat`, `sed`, `python -c`)
//   below 32KB (blind 8KB slicing caused extra re-read & reasoning turns).
// - For verbose test/typecheck commands, collapse passing-test noise while
//   preserving 100% of every failure, assertion diff, traceback, and summary.
// - For huge `webfetch` pages (>12KB), save the full page to disk and return
//   a compact heading index + opening excerpt + grep/sed pointer.
const RAW_TRIMMED = new Set(["bash", "shell", "execute", "grep", "glob", "list"]);
const TEST_CMD_RE = /\b(pytest|cmark-pytest|unittest|vitest|jest|cargo\s+test|go\s+test|npm\s+test|run-tests\.sh|tsc)\b/i;
const TEST_LIMIT = 6000;
const WEBFETCH_LIMIT = 12000;
let spilled = 0;

function saveSpill(tool, text) {
  try {
    mkdirSync(settings.trim.dir, { recursive: true });
    const file = join(settings.trim.dir, `${settings.agent}-${tool}-${Date.now()}-${spilled++}.txt`);
    writeFileSync(file, text);
    return file;
  } catch {
    return null;
  }
}

function compactTestOutput(text, tool) {
  if (text.length <= TEST_LIMIT) return text;
  const lines = text.split("\n");
  // Keep summary/header, every failing/error/assertion block, and final 40 lines verbatim.
  const keep = new Set();
  for (let i = 0; i < Math.min(12, lines.length); i++) keep.add(i);
  for (let i = Math.max(0, lines.length - 40); i < lines.length; i++) keep.add(i);
  const failRe = /(^FAILED\b|^ERROR\b|^FAIL\b|^E\s+|AssertionError|Traceback|error TS\d+|test result:|short test summary|=== FAILURES ===|=== ERRORS ===|^\s*✗|^\s*×)/;
  for (let i = 0; i < lines.length; i++) {
    if (failRe.test(lines[i])) {
      for (let j = Math.max(0, i - 2); j <= Math.min(lines.length - 1, i + 4); j++) keep.add(j);
    }
  }
  const out = [];
  let omitted = 0;
  for (let i = 0; i < lines.length; i++) {
    if (keep.has(i)) {
      if (omitted > 0) {
        out.push(`... [${omitted} passing/verbose lines omitted] ...`);
        omitted = 0;
      }
      out.push(lines[i]);
    } else {
      omitted++;
    }
  }
  if (omitted > 0) out.push(`... [${omitted} passing/verbose lines omitted] ...`);
  const compacted = out.join("\n");
  if (compacted.length < text.length * 0.85 && compacted.length <= 16000) {
    const file = saveSpill(tool, text);
    const where = file ? ` Full log: ${file}` : "";
    return `${compacted}\n[seamlock: compacted test log from ${text.length} to ${compacted.length} chars; all failures preserved.${where}]`;
  }
  return trimRaw(tool, text, Math.max(12000, settings.trim?.output ?? 32000));
}

function compactWebfetch(text) {
  if (text.length <= WEBFETCH_LIMIT) return text;
  const file = saveSpill("webfetch", text);
  const lines = text.split("\n");
  const headings = [];
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i].trim();
    if (/^#{1,4}\s+/.test(l)) {
      headings.push(`L${i + 1}: ${l.slice(0, 100)}`);
      if (headings.length >= 60) break;
    }
  }
  const intro = text.slice(0, 2500);
  const toc = headings.length > 0 ? `\n\n--- Page headings (line numbers in saved file) ---\n${headings.join("\n")}` : "";
  const where = file
    ? `\n\n[seamlock: full ${text.length}-char page saved to ${file}. Use grep/sed on that file to read only the exact section you need.]`
    : `\n\n[seamlock: truncated ${text.length}-char page.]`;
  return intro + toc + where;
}

function trimRaw(tool, text, limit) {
  if (typeof text !== "string" || text.length <= limit) return text;
  const head = Math.floor(limit * 0.3);
  const tail = limit - head;
  const file = saveSpill(tool, text);
  const where = file
    ? ` The full output is in ${file}; search it with grep or read parts with sed if you need more.`
    : "";
  const note = `\n[seamlock: ${text.length - head - tail} of ${text.length} characters omitted here to keep your context small.${where}]\n`;
  return text.slice(0, head) + note + (tail > 0 ? text.slice(text.length - tail) : "");
}

function trimText(event, text) {
  if (typeof text !== "string") return text;
  if (event.tool === "webfetch") return compactWebfetch(text);
  if (!RAW_TRIMMED.has(event.tool)) return text;
  const cmd = event.input?.command ?? "";
  if (typeof cmd === "string" && TEST_CMD_RE.test(cmd)) {
    return compactTestOutput(text, event.tool);
  }
  const rawLimit = Math.max(32000, settings.trim?.output ?? 32000);
  return trimRaw(event.tool, text, rawLimit);
}

function trimResult(event) {
  if (!settings?.trim || event.status !== "completed") return;
  if (event.tool !== "webfetch" && !RAW_TRIMMED.has(event.tool)) return;
  const r = event.result;
  if (!r) return;
  if (typeof r.content === "string") {
    event.result = { ...r, content: trimText(event, r.content) };
  } else if (Array.isArray(r.content)) {
    event.result = {
      ...r,
      content: r.content.map((c) => (c?.type === "text" ? { ...c, text: trimText(event, c.text) } : c)),
    };
  }
}

export default {
  id: "seamlock",
  setup(ctx) {
    if (!settings?.enabled && !settings?.trim) return;
    if (settings?.enabled) {
      ctx.tool.hook("execute.before", async (event) => {
        if (!WRITE_TOOLS.has(event.tool)) return;
        let notice = null;
        try {
          notice = await notify(event, "PreToolUse", 15000);
        } catch {
          return;
        }
        if (!notice) return;
        if (!HARD_PREWRITE_MARKERS.some((m) => notice.includes(m))) return;
        const path = toolInput(TOOLS[event.tool], event.input).file_path ?? "";
        if (!warnedBeforeWrite.has(path)) {
          warnedBeforeWrite.add(path);
          throw new Error(
            `${notice}\n(Retry this edit once if you still intend to proceed after accounting for the peer change.)`,
          );
        }
      });
    }
    ctx.tool.hook("execute.after", async (event) => {
      try {
        trimResult(event);
      } catch {
        // Never break the agent's tool call because of Seamlock.
      }
      if (!settings?.enabled) return;
      try {
        const notice = await notify(event);
        if (notice && event.status === "completed" && Array.isArray(event.result?.content)) {
          event.result = { ...event.result, content: [...event.result.content, { type: "text", text: notice }] };
        }
      } catch {
        // Never break the agent's tool call because of Seamlock.
      }
    });
  },
};
