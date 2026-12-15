import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";

export type Provider = "claude" | "codex";
export type RouteMode = "direct" | "auto" | Provider | "qwen" | "glm";
export interface RouterConfig { version: 1; mode: RouteMode; base_url: string; api_key: string; models: Record<Provider, { quality: string; fast: string }>; }
export function validateConfig(value: unknown): RouterConfig {
  const c = value as RouterConfig;
  if (!c || c.version !== 1 || !["direct", "auto", "claude", "codex", "qwen", "glm"].includes(c.mode)) throw new Error("Invalid model route");
  let url: URL; try { url = new URL(c.base_url); } catch { throw new Error("Invalid router endpoint"); }
  const local = url.protocol === "http:" && ["localhost", "127.0.0.1", "[::1]"].includes(url.hostname);
  const remotePort = url.port || (url.protocol === "https:" ? "443" : "");
  const allowed = (process.env.AUGMENTAGENT_MODEL_ROUTER_ALLOWED_HOSTS || "").split(",").some((entry) => entry.trim().toLowerCase() === `${url.hostname}:${remotePort}`.toLowerCase());
  if (!(local || (!!remotePort && allowed && url.protocol === "https:")) || url.username || url.password || url.search || url.hash || url.pathname !== "/v1") throw new Error("Router endpoint must be loopback or an explicitly allowed remote /v1 endpoint");
  if (typeof c.api_key !== "string" || !c.api_key.trim() || /[\x00-\x1f\x7f]/.test(c.api_key)) throw new Error("Missing or invalid router API key");
  for (const [provider, prefix] of [["claude", "cc/"], ["codex", "cx/"]] as const) for (const tier of ["quality", "fast"] as const) {
    const model = c.models?.[provider]?.[tier];
    if (typeof model !== "string" || !model.startsWith(prefix) || model.length <= prefix.length || model.length > 160 || !/^[a-zA-Z0-9_./:-]+$/.test(model)) throw new Error("Models must stay within their provider: cc/ for Claude, cx/ for Codex");
  }
  return c;
}
export function publicConfig(c: RouterConfig | null) { return c && { version: c.version, mode: c.mode, base_url: c.base_url, models: c.models, has_key: !!c.api_key }; }
export class ModelRouterStore {
  constructor(public readonly file = process.env.AUGMENTAGENT_MODEL_ROUTER_CONFIG || path.join(process.env.XDG_CONFIG_HOME || path.join(os.homedir(), ".config"), "augmentagent", "model-router.json")) {}
  read(): RouterConfig | null { let raw: string; try { raw = fs.readFileSync(this.file, "utf8"); } catch (e) { if ((e as NodeJS.ErrnoException).code === "ENOENT") return null; throw new Error("Cannot read model router configuration"); } try { return validateConfig(JSON.parse(raw)); } catch { throw new Error("Invalid model router configuration"); } }
  write(value: RouterConfig): void { const c = validateConfig(value), tmp = `${this.file}.${crypto.randomUUID()}.tmp`; try { fs.mkdirSync(path.dirname(this.file), { recursive: true, mode: 0o700 }); const fd = fs.openSync(tmp, "wx", 0o600); try { fs.writeFileSync(fd, JSON.stringify(c, null, 2) + "\n"); fs.fsyncSync(fd); } finally { fs.closeSync(fd); } fs.renameSync(tmp, this.file); } catch (error) { fs.rmSync(tmp, { force: true }); console.error("[model-router] configuration write failed", error); throw new Error("Cannot save model router configuration"); } }
}
export interface Account { id: string; provider: Provider; name: string; active: boolean; priority?: number; status: string; lastError?: string; expiresAt?: string; lastRefreshAt?: string; }
export type ManagementTokenResolver = () => string | null;
export function managementToken(): string | null {
  try { const token = execFileSync("secret-tool", ["lookup", "service", "augmentagent", "key", "omniroute-management"], { encoding: "utf8", timeout: 2000 }).trim(); return /^oma_live_[A-Za-z0-9_-]+$/.test(token) ? token : null; } catch { return null; }
}
export class RouterClient {
  constructor(private readonly config: RouterConfig, private readonly request: typeof fetch = fetch, private readonly tokenFor: ManagementTokenResolver = managementToken) { validateConfig(config); }
  available() { return !!this.tokenFor(); }
  async api(endpoint: string, method = "GET", body?: unknown): Promise<any> {
    const token = this.tokenFor();
    if (!token) throw new Error("Gateway account management is unavailable until its write access token is installed");
    const response = await this.request(`${this.config.base_url.slice(0, -3)}${endpoint}`, { method, headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" }, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(30000), redirect: "error" });
    if (!response.ok) throw new Error(response.status === 401 || response.status === 403 ? "Gateway management token was rejected" : `OmniRoute request failed (${response.status})`);
    return response.json();
  }
  async accounts(): Promise<Account[]> {
    const data = await this.api("/api/providers");
    if (!data || !Array.isArray(data.connections)) throw new Error("Invalid account response from OmniRoute");
    return data.connections.map((c: any) => {
      if (!c || typeof c.id !== "string" || !["claude", "codex"].includes(c.provider) || typeof c.isActive !== "boolean") throw new Error("Invalid account response from OmniRoute");
      const safe = (v: unknown) => typeof v === "string" && v.length <= 1000 && !/(?:oma_|sk-|token|bearer|refresh)/i.test(v) ? v : undefined;
      return { id: c.id, provider: c.provider, name: safe(c.name) || "Connected account", active: c.isActive, priority: Number.isInteger(c.priority) ? c.priority : undefined, status: safe(c.testStatus) || "unknown", lastError: safe(c.lastError), expiresAt: safe(c.expiresAt), lastRefreshAt: safe(c.lastRefreshAt) };
    });
  }
  async updateAccount(id: string, active: boolean): Promise<void> { if (!(await this.accounts()).some((a) => a.id === id)) throw new Error("Account not found"); await this.api("/api/providers", "PUT", { ids: [id], isActive: active }); }
  async testAccount(id: string): Promise<void> { await this.api(`/api/providers/${encodeURIComponent(id)}/test`, "POST"); }
}
interface Pending { client: RouterClient; provider: Provider; state?: string; expires: number; deviceCode?: string; }
export class AccountAuth {
  private pending = new Map<string, Pending>();
  constructor(private clientFor: RouterClient | (() => RouterClient)) {}
  private client() { return typeof this.clientFor === "function" ? this.clientFor() : this.clientFor; }
  async start(provider: Provider) {
    if (!["claude", "codex"].includes(provider)) throw new Error("Unsupported provider");
    for (const [id, pending] of this.pending) if (pending.expires < Date.now()) this.pending.delete(id);
    if (this.pending.size >= 20) throw new Error("Finish an existing account connection first");
    const client = this.client(), data = await client.api(provider === "claude" ? "/api/oauth/claude/authorize" : "/api/oauth/codex/device-code", "POST");
    const id = crypto.randomUUID();
    if (provider === "claude") { if (typeof data.authUrl !== "string" || typeof data.state !== "string") throw new Error("Invalid authorization response"); this.pending.set(id, { client, provider, state: data.state, expires: Date.now() + 600000 }); return { id, provider, authUrl: data.authUrl }; }
    if (typeof data.userCode !== "string" || typeof data.deviceCode !== "string" || typeof data.verificationUri !== "string") throw new Error("Invalid device authorization response");
    this.pending.set(id, { client, provider, deviceCode: data.deviceCode, expires: Date.now() + 600000 }); return { id, provider, userCode: data.userCode, verificationUri: data.verificationUri };
  }
  async finish(id: string, callback: string): Promise<void> {
    const p = this.pending.get(id); if (!p || p.expires < Date.now()) { this.pending.delete(id); throw new Error("Connection expired. Start again."); }
    this.pending.delete(id);
    if (p.provider === "codex") { await p.client.api("/api/oauth/codex/device-complete", "POST", { deviceCode: p.deviceCode }); return; }
    let code: string | null = null, state: string | null = null;
    try { const url = new URL(callback); if (url.origin !== "https://console.anthropic.com" || url.pathname !== "/oauth/code/callback") throw new Error(); code = url.searchParams.get("code"); state = url.searchParams.get("state"); } catch { [code, state] = callback.split("#"); }
    if (!code || state !== p.state) throw new Error("Callback state does not match this connection");
    await p.client.api("/api/oauth/claude/exchange", "POST", { code, state });
  }
  async importClaude(token: string): Promise<void> { if (!/^sk-ant-oat[\w-]+$/.test(token)) throw new Error("Invalid Claude setup token"); await this.client().api("/api/oauth/claude/import-token", "POST", { token }); }
}
