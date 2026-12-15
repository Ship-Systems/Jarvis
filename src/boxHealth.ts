// #3493 (spec D5/D6) — the dashboard's Box health panel reads the status file
// `augmentagent resource watch` writes every five minutes. It never measures
// disks itself, so the panel and the Discord alerts cannot disagree.
import fs from "fs";
import os from "os";
import path from "path";

export type BoxHealth =
  | { state: "fresh" | "stale"; ageSeconds: number; status: any }
  | { state: "missing" | "malformed"; error: string };

/** Same rule as the Rust `state_dir::resolve`: an absolute XDG_STATE_HOME,
 *  else ~/.local/state. */
export function statusPath(env: NodeJS.ProcessEnv = process.env, home: string = os.homedir()): string {
  const xdg = env.XDG_STATE_HOME;
  const base = xdg && path.isAbsolute(xdg) ? xdg : path.join(home, ".local", "state");
  return path.join(base, "augmentagent", "resource-status.json");
}

/** Fresh or stale by the file's own `generated_at` and `stale_after_s`.
 *  A stale file keeps its last reading so the page can show it under a
 *  "monitor not reporting" banner. */
export function readBoxHealth(file: string = statusPath(), now: number = Date.now()): BoxHealth {
  let text: string;
  try {
    text = fs.readFileSync(file, "utf8");
  } catch (e) {
    return { state: "missing", error: (e as Error).message };
  }
  let status: any;
  try {
    status = JSON.parse(text);
  } catch (e) {
    return { state: "malformed", error: (e as Error).message };
  }
  const at = Date.parse(status?.generated_at ?? "");
  if (status?.schema !== 1 || Number.isNaN(at)) {
    return { state: "malformed", error: "unknown schema or no generated_at" };
  }
  const staleAfter = Number.isFinite(status.stale_after_s) ? status.stale_after_s : 900;
  const ageSeconds = Math.max(0, Math.round((now - at) / 1000));
  return { state: ageSeconds > staleAfter ? "stale" : "fresh", ageSeconds, status };
}
