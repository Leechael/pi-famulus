/**
 * Shell interpreter & dialect resolution shared by Direct bash, task_start,
 * monitor, child bash, and Codemode tools.bash.
 *
 * Resolves Pi's configured `shellPath` (falling back to Pi's getShellConfig(),
 * never guessing from login $SHELL), forwards the exact interpreter to the Rust
 * manager, and surfaces the active dialect in tool descriptions.
 */
import { execFileSync } from "node:child_process";
import { accessSync, constants } from "node:fs";
import { basename } from "node:path";
import { getShellConfig } from "@earendil-works/pi-coding-agent";
import type { ShellSpec } from "./manager-client.ts";

export interface ResolvedShell {
  spec: ShellSpec;
  dialect: string;
}

const dialectCache = new Map<string, string>();

function validateShellPath(shellPath: string): void {
  try {
    accessSync(shellPath, constants.X_OK);
  } catch (err) {
    const reason = (err as NodeJS.ErrnoException).code ?? (err as Error).message;
    throw new Error(`Configured shellPath "${shellPath}" is not executable (${reason})`);
  }
}

function detectDialect(shellPath: string): string {
  const cached = dialectCache.get(shellPath);
  if (cached) return cached;
  const base = basename(shellPath);
  let dialect = `${base} (non-interactive)`;
  try {
    const out = execFileSync(shellPath, ["--version"], {
      encoding: "utf8",
      timeout: 1500,
      stdio: ["ignore", "pipe", "ignore"],
    });
    const first = out.split(/\r?\n/)[0]?.trim() ?? "";
    const bashMatch = /GNU bash,\s*version\s+(\d+\.\d+)/i.exec(first);
    const zshMatch = /zsh\s+(\d+\.\d+)/i.exec(first);
    if (bashMatch) dialect = `Bash ${bashMatch[1]} (non-interactive)`;
    else if (zshMatch) dialect = `zsh ${zshMatch[1]} (non-interactive)`;
    else if (/dash/i.test(base)) dialect = "dash (non-interactive)";
    else if (base === "sh") dialect = "sh (non-interactive)";
  } catch {
    // Some shells (e.g. /bin/sh on macOS/dash) do not support --version.
    if (base === "sh") dialect = "sh (non-interactive)";
    else if (base === "bash") dialect = "Bash (non-interactive)";
    else if (base === "zsh") dialect = "zsh (non-interactive)";
  }
  dialectCache.set(shellPath, dialect);
  return dialect;
}

/**
 * Resolve the active shell interpreter for a session.
 * If `customShellPath` is explicitly set and unavailable/not executable,
 * throws rather than silently falling back to `/bin/sh`.
 */
export function resolveSessionShell(customShellPath?: string): ResolvedShell {
  const trimmed = customShellPath?.trim();
  if (trimmed) {
    validateShellPath(trimmed);
  }
  const cfg = getShellConfig(trimmed || undefined);
  const spec: ShellSpec = {
    path: cfg.shell,
    args: [...cfg.args],
    ...(cfg.commandTransport ? { command_transport: cfg.commandTransport } : {}),
  };
  return {
    spec,
    dialect: detectDialect(cfg.shell),
  };
}

/** Safe dialect label for prompt/description construction at startup. */
export function safeShellDialect(customShellPath?: string): string {
  try {
    return resolveSessionShell(customShellPath).dialect;
  } catch {
    return customShellPath?.trim()
      ? `${basename(customShellPath.trim())} (unavailable)`
      : "sh (non-interactive)";
  }
}

/** Clear cached dialect probes (for tests). */
export function clearShellDialectCache(): void {
  dialectCache.clear();
}
