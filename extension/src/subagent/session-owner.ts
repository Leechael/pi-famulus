/**
 * `<home>/sessions/<sid>/owner.json`: which process owns the session. The
 * daemon spares a live owner's directory.
 */
import { mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const ownerPath = (home: string, sessionId: string): string => join(home, "sessions", sessionId, "owner.json");

export function writeSessionOwner(home: string, sessionId: string, extensionVersion: string, startedAt: number): void {
  const path = ownerPath(home, sessionId);
  const temporary = `${path}.${process.pid}.tmp`;
  try {
    mkdirSync(join(home, "sessions", sessionId), { recursive: true });
    writeFileSync(temporary, JSON.stringify({ pid: process.pid, started_at: startedAt, extension_version: extensionVersion }));
    renameSync(temporary, path);
  } catch {
    // Without the marker the daemon treats this like an older extension.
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
