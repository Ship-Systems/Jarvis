// A deploy restarts the dashboard. systemd holds the listening socket, so new
// requests queue for the next process; this lets requests already in flight
// (a message being sent) finish instead of being cut off. SSE streams never
// finish, so they are not waited for: new requests queue until this process
// exits, and the streams' clients reconnect.

import type { IncomingMessage, Server, ServerResponse } from "node:http";

export interface GracefulShutdownOptions {
  proc?: NodeJS.EventEmitter;
  exit?: (code: number) => void;
  timeoutMs?: number;
}

export function installGracefulShutdown(server: Server, opts: GracefulShutdownOptions = {}): void {
  const proc = opts.proc ?? process;
  const exit = opts.exit ?? ((code: number) => process.exit(code));
  // The longest request is an approval, which gets 60 s from the daemon.
  const timeoutMs = opts.timeoutMs ?? 75_000;
  const open = new Set<ServerResponse>();
  server.on("request", (_req: IncomingMessage, res: ServerResponse) => {
    open.add(res);
    res.once("close", () => open.delete(res));
  });
  // `_header` is the header block as sent; getHeader() does not see headers
  // passed to writeHead(), which is how every stream here starts.
  const isStream = (res: ServerResponse) =>
    /^content-type: *text\/event-stream/im.test((res as { _header?: string | null })._header ?? "");
  let stopping = false;
  const stop = () => {
    if (stopping) return;
    stopping = true;
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      clearInterval(idle);
      clearTimeout(deadline);
      exit(0);
    };
    // Keep-alive connections go idle once their response ends: close them so
    // server.close() can complete.
    const idle = setInterval(() => {
      server.closeIdleConnections();
      if ([...open].every(isStream)) finish();
    }, 50);
    const deadline = setTimeout(finish, timeoutMs);
    idle.unref?.();
    deadline.unref?.();
    server.close(finish);
    server.closeIdleConnections();
  };
  proc.on("SIGTERM", stop);
  proc.on("SIGINT", stop);
}
