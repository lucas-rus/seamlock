// Seamlock adapter for OpenCode (plugin format of OpenCode 2.x).
//
// Forwards completed tool calls to the Seamlock daemon synchronously so
// OpenCode's parallel tool-call loop never double-resumes across async ticks.
// Any actionable coordination notice the daemon returns is appended to the
// tool result so the model sees it cleanly.
//
// The plugin reads its settings from `seamlock.json` in the parent directory
// (the agent's OPENCODE_CONFIG_DIR). The finish gate is driven by `seamlock run`.

import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { isAbsolute, join, sep } from "node:path"; // `sep`: own_paths.js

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

function notify(event, hookEvent = "PostToolUse", timeout = 120000) {
  const tool = TOOLS[event.tool];
  if (!tool) return null;
  const payload = { session_id: event.sessionID, tool_name: tool, tool_input: toolInput(tool, event.input) };
  const r = spawnSync(
    settings.exe,
    ["hook", "--addr", settings.addr, "--agent", settings.agent, "--event", hookEvent],
    { input: JSON.stringify(payload), encoding: "utf8", timeout },
  );
  if (r.status !== 0 || !r.stdout?.trim()) return null;
  try {
    return JSON.parse(r.stdout)?.hookSpecificOutput?.additionalContext ?? null;
  } catch {
    return null;
  }
}

// Signal-preserving output compaction (settings.trim):
// - Never blind-truncate ordinary shell file reads (`cat`, `sed`, `python -c`)
//   below 32KB (blind 8KB slicing caused extra re-read & reasoning turns).
// - For verbose test/typecheck commands, collapse passing-test noise while
//   preserving 100% of every failure, assertion diff, traceback, and summary.
// - For huge `webfetch` pages (>12KB), save the full page to disk and return
//   a compact heading index + opening excerpt + grep/sed pointer.
const RAW_TRIMMED = new Set(["bash", "shell", "execute", "grep", "glob", "list"]);
// Test runners and project test scripts (`./scripts/test.sh`, `check.sh`, `make test`, ...).
const TEST_CMD_RE =
  /\b(pytest|cmark-pytest|unittest|vitest|jest|mocha|rspec|phpunit|cargo\s+test|go\s+test|(npm|pnpm|yarn|bun|deno)\s+(run\s+)?test|node\s+--test|make\s+(test|check)|(mvn|gradle|gradlew|dotnet)\s+test|run-tests\.sh|tsc)\b|\b(test|tests|check|run_tests)\.sh\b/i;
// A passing run's per-test lines are re-read on every later step: keep only
// the summary and every failure once the log is longer than this.
const TEST_LIMIT = 2500;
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

// Lines that only say "this test passed" (or are scaffolding around one), in
// the common runners' formats: TAP / node --test, unittest -v, pytest dots,
// jest/vitest ticks, go -v, cargo test. Failures and summaries never match.
const PASS_LINE_RE =
  /^(ok \d+\b.*|# Subtest: .*|\s+---|\s+\.\.\.|\s+duration_ms: .*|\s+type: 'test'|.* \.\.\. ok|\s*[✓✔√] .*|=== RUN .*|\s*--- PASS: .*|test .* \.\.\. ok|[.sx]+\s*(\[\s*\d+%\])?|\S+\.py [.sx]+\s*(\[\s*\d+%\])?)$/;

/// The log without the lines of tests that passed: what is left is the
/// summary and every failure, verbatim.
function dropPassingLines(text) {
  const lines = text.split("\n");
  const kept = lines.filter((l) => !PASS_LINE_RE.test(l));
  const dropped = lines.length - kept.length;
  if (dropped === 0) return text;
  return `${kept.join("\n")}\n[seamlock: ${dropped} lines of passing tests omitted]`;
}

function compactTestOutput(text, tool) {
  if (text.length <= TEST_LIMIT) return text;
  const lean = dropPassingLines(text);
  if (lean.length <= TEST_LIMIT || lean.length < text.length * 0.6) {
    const file = saveSpill(tool, text);
    return file ? `${lean}\n[seamlock: full log: ${file}]` : lean;
  }
  const lines = lean.split("\n");
  // Keep summary/header, every failing/error/assertion block, and final 40 lines verbatim.
  const keep = new Set();
  for (let i = 0; i < Math.min(12, lines.length); i++) keep.add(i);
  for (let i = Math.max(0, lines.length - 40); i < lines.length; i++) keep.add(i);
  const failRe = /(^FAILED\b|^ERROR\b|^FAIL\b|^E\s+|AssertionError|Traceback|error TS\d+|test result:|short test summary|=== FAILURES ===|=== ERRORS ===|^\s*✗|^\s*×|^\s*✖|^\s*not ok\b|^# (fail|pass|tests)\b|^Ran \d+ tests?|^(OK|FAILED)\b)/;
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

function saveSharedUrl(url, text) {
  const dir = settings?.trim?.shared_cache;
  if (!dir || typeof url !== "string" || !url) return saveSpill("webfetch", text);
  try {
    mkdirSync(dir, { recursive: true });
    const key = createHash("sha256").update(url).digest("hex").slice(0, 16);
    const file = join(dir, `url-${key}.txt`);
    if (!existsSync(file)) writeFileSync(file, text);
    return file;
  } catch {
    return saveSpill("webfetch", text);
  }
}

function compactWebfetch(text, url) {
  if (text.length <= WEBFETCH_LIMIT) return text;
  const file = saveSharedUrl(url, text);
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
    ? `\n\n[seamlock: full ${text.length}-char page cached at ${file}. Use grep/sed on that file to read only the exact section you need.]`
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
  if (event.tool === "webfetch") return compactWebfetch(text, event.input?.url);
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
      const toWorktree = seamlockOwnPaths(settings.project, settings.worktree);
      ctx.tool.hook("execute.before", async (event) => {
        try {
          toWorktree(event, WRITE_TOOLS.has(event.tool));
        } catch {
          // Never break the agent's tool call because of Seamlock.
        }
        if (!WRITE_TOOLS.has(event.tool)) return;
        let notice = null;
        try {
          notice = notify(event, "PreToolUse", 15000);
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
        const notice = notify(event);
        if (notice && event.status === "completed" && Array.isArray(event.result?.content)) {
          event.result = { ...event.result, content: [...event.result.content, { type: "text", text: notice }] };
        }
      } catch {
        // Never break the agent's tool call because of Seamlock.
      }
    });
  },
};
