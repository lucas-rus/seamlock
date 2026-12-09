// Seamlock ambient plugin for standalone OpenCode 2.x sessions.
//
// Installed by `seamlock setup --hooks` into ~/.config/opencode/plugins/.
// Coordinates any parallel OpenCode / Claude Code sessions sharing the same
// Git repository (including linked worktrees) via `~/.seamlock/daemons/`, with
// zero files written inside the repository. Fails open if Seamlock is absent.

import { spawnSync } from "node:child_process";
import { dirname, isAbsolute, join } from "node:path";

const EXE = process.env.SEAMLOCK_EXE || "__SEAMLOCK_EXE__";

const TOOLS = {
  read: "Read",
  grep: "Grep",
  edit: "Edit",
  write: "Write",
  patch: "Edit",
  apply_patch: "Edit",
  multiedit: "MultiEdit",
  bash: "Bash",
  shell: "Bash",
  execute: "Bash",
};

const WRITE_TOOLS = new Set(["edit", "write", "patch", "apply_patch", "multiedit"]);
const warnedBeforeWrite = new Set();

function resolveCwd(ctx, event) {
  const direct =
    event?.directory ??
    event?.cwd ??
    event?.worktree ??
    ctx?.directory ??
    ctx?.worktree ??
    ctx?.project?.worktree;
  if (typeof direct === "string" && direct.length > 0) return direct;
  const raw = event?.input?.filePath ?? event?.input?.file_path ?? event?.input?.path;
  if (typeof raw === "string" && isAbsolute(raw)) return dirname(raw);
  return process.cwd();
}

function toolInput(cwd, input) {
  const raw = input?.filePath ?? input?.file_path ?? input?.path;
  const out = {};
  if (typeof raw === "string") out.file_path = isAbsolute(raw) ? raw : join(cwd, raw);
  if (typeof input?.pattern === "string") out.pattern = input.pattern;
  else if (typeof input?.query === "string") out.pattern = input.query;
  if (Number.isInteger(input?.offset)) out.offset = input.offset;
  if (Number.isInteger(input?.limit)) out.limit = input.limit;
  if (typeof input?.command === "string") out.command = input.command;
  const oldStr = input?.oldString ?? input?.old_string;
  if (typeof oldStr === "string") out.old_string = oldStr;
  return out;
}

function sendHook(ctx, event, hookEvent, timeout) {
  const toolKey = typeof event?.tool === "string" ? event.tool.toLowerCase() : "";
  const tool = TOOLS[toolKey];
  if (!tool) return null;
  const cwd = resolveCwd(ctx, event);
  const payload = {
    session_id: event.sessionID,
    cwd,
    tool_name: tool,
    tool_input: toolInput(cwd, event.input),
  };
  const r = spawnSync(EXE, ["hook", "--auto", "--event", hookEvent], {
    input: JSON.stringify(payload),
    encoding: "utf8",
    timeout,
  });
  if (r.status !== 0 || !r.stdout?.trim()) return null;
  try {
    return JSON.parse(r.stdout)?.hookSpecificOutput?.additionalContext ?? null;
  } catch {
    return null;
  }
}

function sendPromptBrief(ctx, event, prompt) {
  const cwd = resolveCwd(ctx, event);
  const payload = { session_id: event?.sessionID, cwd, prompt };
  const r = spawnSync(EXE, ["hook", "--auto", "--event", "UserPromptSubmit"], {
    input: JSON.stringify(payload),
    encoding: "utf8",
    timeout: 5000,
  });
  if (r.status !== 0 || !r.stdout?.trim()) return null;
  try {
    return JSON.parse(r.stdout)?.hookSpecificOutput?.additionalContext ?? null;
  } catch {
    return null;
  }
}

export default {
  id: "seamlock-ambient",
  setup(ctx) {
    // Prompt-scoped PageRank briefing on OpenCode 2.x chat/prompt hook when available.
    try {
      const hookFn = ctx?.chat?.hook ?? ctx?.session?.hook;
      if (typeof hookFn === "function") {
        hookFn("message.before", async (event) => {
          const text = typeof event?.text === "string" ? event.text : event?.prompt;
          if (!text) return;
          const brief = sendPromptBrief(ctx, event, text);
          if (brief) {
            if (typeof event.text === "string") event.text = `${brief}\n\n${event.text}`;
            else if (typeof event.prompt === "string") event.prompt = `${brief}\n\n${event.prompt}`;
          }
        });
      }
    } catch {
      // Optional hook; never break older/newer OpenCode plugin hosts.
    }

    ctx.tool.hook("execute.before", async (event) => {
      const toolKey = typeof event?.tool === "string" ? event.tool.toLowerCase() : "";
      if (!WRITE_TOOLS.has(toolKey)) return;
      let notice = null;
      try {
        notice = sendHook(ctx, event, "PreToolUse", 5000);
      } catch {
        return;
      }
      if (!notice) return;
      const cwd = resolveCwd(ctx, event);
      const path = toolInput(cwd, event.input).file_path ?? "";
      if (!warnedBeforeWrite.has(path)) {
        warnedBeforeWrite.add(path);
        throw new Error(
          `${notice}\n(Retry this edit once if you still intend to proceed after accounting for the peer change.)`,
        );
      }
    });

    ctx.tool.hook("execute.after", async (event) => {
      try {
        const notice = sendHook(ctx, event, "PostToolUse", 15000);
        if (notice && event.status === "completed" && Array.isArray(event.result?.content)) {
          event.result = { ...event.result, content: [...event.result.content, { type: "text", text: notice }] };
        }
      } catch {
        // Never break the agent's tool call because of Seamlock.
      }
    });
  },
};
