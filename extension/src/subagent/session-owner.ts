/**
 * `<home>/sessions/<sid>/owner.json`: the pi process that owns the session. The
 * daemon keeps the session's directory while that process is alive.
 */
import { mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const ownerPath = (home: string, sessionId: string): string => join(home, "sessions", sessionId, "owner.json");

export function writeSessionOwner(home: string, sessionId: string, extensionVersion: string): void {
  const path = ownerPath(home, sessionId);
  const temporary = `${path}.${process.pid}.tmp`;
  const owner = { pid: process.pid, started_at: Math.round(performance.timeOrigin), extension_version: extensionVersion };
  try {
    mkdirSync(join(home, "sessions", sessionId), { recursive: true });
    writeFileSync(temporary, JSON.stringify(owner));
    renameSync(temporary, path);
  } finally {
    rmSync(temporary, { force: true });
  }
}

/** Remove the marker only while it still names this process. */
export function removeSessionOwner(home: string, sessionId: string): void {
  const path = ownerPath(home, sessionId);
  try {
    if ((JSON.parse(readFileSync(path, "utf8")) as { pid?: unknown }).pid === process.pid) rmSync(path);
  } catch {
    // Absent or unreadable: not ours to remove.
  }
}
