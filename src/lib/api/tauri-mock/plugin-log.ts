/**
 * Tauri `@tauri-apps/plugin-log` mock for browser/web-server mode.
 * 前端日志直接落到 console；生产环境可后续改为 POST 到后端日志接口。
 */

type LogLevel = "trace" | "debug" | "info" | "warn" | "error";

function write(level: LogLevel, message: string, ..._extra: unknown[]): Promise<void> {
  try {
    const line = `[frontend][${level}] ${message}`;
    if (level === "error") console.error(line);
    else if (level === "warn") console.warn(line);
    else console.log(line);
  } catch {
    // ignore
  }
  return Promise.resolve();
}

export function trace(message: string, ...extra: unknown[]): Promise<void> {
  return write("trace", message, ...extra);
}

export function debug(message: string, ...extra: unknown[]): Promise<void> {
  return write("debug", message, ...extra);
}

export function info(message: string, ...extra: unknown[]): Promise<void> {
  return write("info", message, ...extra);
}

export function warn(message: string, ...extra: unknown[]): Promise<void> {
  return write("warn", message, ...extra);
}

export function error(message: string, ...extra: unknown[]): Promise<void> {
  return write("error", message, ...extra);
}

export function attachConsole(): Promise<() => void> {
  return Promise.resolve(() => {});
}

export function attachLogger(_target?: unknown): Promise<() => void> {
  return Promise.resolve(() => {});
}
