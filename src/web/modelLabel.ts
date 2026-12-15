// #3491 — the model a chat thread runs on, for the chip in the thread header.
// The thread's own selection (`/model`, model-selection.json, key
// `web:<thread>`), else the default selection, else Claude. A dashboard turn
// from an Access login runs in owner full mode, which is Claude-only: with
// another provider selected the turn runs the normal preset ("limited mode").

import fs from "node:fs";
import os from "node:os";
import path from "node:path";

type Env = Record<string, string | undefined>;

interface Selection {
  default?: string | null;
  conversations?: Record<string, string>;
}

const PROVIDER_NAMES: Record<string, string> = {
  claude: "Claude",
  codex: "Codex",
  gemini: "Gemini",
  cerebras: "Cerebras",
  qwen: "Qwen",
  glm: "GLM",
  yolo: "Yolo",
};

/** `claude-opus-4-5-20251101` → `Opus 4.5`; `opus` → `Opus`. */
export function prettyModel(id: string): string {
  const name = id
    .trim()
    .replace(/^claude-/, "")
    .replace(/-\d{8}$/, "")
    .replace(/-(\d+)-(\d+)$/, " $1.$2")
    .replace(/-/g, " ");
  return name ? name[0].toUpperCase() + name.slice(1) : "";
}

export function modelLabel(input: { selection: Selection | null; threadId: string; fullMode: boolean; env: Env }): {
  text: string;
  title: string;
  fullMode: boolean;
} {
  const { selection, threadId, env } = input;
  const chosen = selection?.conversations?.[`web:${threadId}`] ?? selection?.default ?? null;
  const provider = (chosen || "claude").toLowerCase();
  const fullModeOn = input.fullMode && env.AUGMENTAGENT_FULL_MODE !== "off";
  if (provider === "claude") {
    const pinned = env.AUGMENTAGENT_MODEL_CLAUDE_QUALITY || env.AUGMENTAGENT_OPUS_MODEL || "opus";
    const name = `Claude ${prettyModel(pinned)}`;
    return {
      text: fullModeOn ? `${name} · full mode` : name,
      title: fullModeOn
        ? "Full mode: Claude Code on the Legion with your skills, tools and MCP servers"
        : "The model this thread runs on",
      fullMode: fullModeOn,
    };
  }
  const name = PROVIDER_NAMES[provider] ?? provider;
  return {
    text: fullModeOn ? `${name} · limited mode` : name,
    title: fullModeOn
      ? "This thread selected another provider, so it runs without full mode. Select Claude with /model to use full mode."
      : "The model this thread runs on",
    fullMode: false,
  };
}

/** The selection file, as the daemon resolves it. */
export function selectionPath(env: Env): string {
  if (env.AUGMENTAGENT_MODEL_SELECTION_CONFIG) return env.AUGMENTAGENT_MODEL_SELECTION_CONFIG;
  const config = env.XDG_CONFIG_HOME || path.join(env.HOME || os.homedir(), ".config");
  return path.join(config, "augmentagent", "model-selection.json");
}

export function threadModelInfo(threadId: string, fullMode: boolean, env: Env = process.env) {
  let selection: Selection | null = null;
  try {
    selection = JSON.parse(fs.readFileSync(selectionPath(env), "utf8"));
  } catch {
    selection = null;
  }
  return modelLabel({ selection, threadId, fullMode, env });
}
