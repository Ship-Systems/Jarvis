// A deploy restarts the dashboard. systemd holds the listening socket, so new
// requests queue for the next process; this lets requests already in flight
// (a message being sent) finish instead of being cut off. Requests that never
// finish (SSE streams) are dropped after `timeoutMs`; their clients reconnect.

import type { Server } from "node:http";

export interface GracefulShutdownOptions {
  proc?: NodeJS.EventEmitter;
  exit?: (code: number) => void;
  timeoutMs?: number;
}

export function installGracefulShutdown(server: Server, opts: GracefulShutdownOptions = {}): void {
  const proc = opts.proc ?? process;
  const exit = opts.exit ?? ((code: number) => process.exit(code));
  const timeoutMs = opts.timeoutMs ?? 8000;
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
    const idle = setInterval(() => server.closeIdleConnections(), 50);
    const deadline = setTimeout(finish, timeoutMs);
    idle.unref?.();
    deadline.unref?.();
    server.close(finish);
    server.closeIdleConnections();
  };
  proc.on("SIGTERM", stop);
  proc.on("SIGINT", stop);
}
