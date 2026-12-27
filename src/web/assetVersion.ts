// Cloudflare rewrites static assets to `Cache-Control: max-age=14400`, so a
// browser keeps an old web.js or tailwind.css for up to four hours after a
// deploy. Views load assets as `asset("/web.js")` → `/web.js?v=<hash>`: the
// URL changes whenever the file does, and express.static ignores the query.

import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

export function assetUrlFor(publicDir: string): (p: string) => string {
  const root = path.resolve(publicDir);
  const seen = new Map<string, { mtimeMs: number; size: number; url: string }>();
  return (p: string) => {
    if (!p.startsWith("/")) return p;
    const file = path.resolve(root, "." + p);
    if (!file.startsWith(root + path.sep)) return p;
    let stat: fs.Stats;
    try {
      stat = fs.statSync(file);
    } catch {
      return p;
    }
    const hit = seen.get(file);
    if (hit && hit.mtimeMs === stat.mtimeMs && hit.size === stat.size) return hit.url;
    const hash = crypto.createHash("sha1").update(fs.readFileSync(file)).digest("hex").slice(0, 10);
    const url = `${p}?v=${hash}`;
    seen.set(file, { mtimeMs: stat.mtimeMs, size: stat.size, url });
    return url;
  };
}

/** Expose `asset(path)` to every view rendered by `app`. */
export function installAssetUrls(app: { locals: Record<string, unknown> }, publicDir: string): void {
  app.locals.asset = assetUrlFor(publicDir);
}
