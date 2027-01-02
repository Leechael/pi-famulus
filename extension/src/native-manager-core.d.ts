export interface NativeManagerCoreOptions {
  platform?: string;
  arch?: string;
  version: string;
  resolve?: (specifier: string) => string;
  resolveInstalled?: (specifier: string) => string;
  from?: string;
  defaultFrom?: string;
  stopAt?: string;
  cacheDir?: string | false;
}

export interface NativeCacheCoreOptions {
  version?: string;
  platform?: string;
  arch?: string;
  env?: NodeJS.ProcessEnv;
  home?: string;
}

export interface EnsureNativeCoreOptions extends NativeManagerCoreOptions {
  env?: NodeJS.ProcessEnv;
  npmCommand?: string;
  spawn?: (
    command: string,
    args: string[],
    options?: { timeout?: number; windowsHide?: boolean; encoding?: "utf8" },
  ) => { status: number | null; error?: Error };
}

export function nativePackageName(platform: string, arch: string): string | null;
export function nativeCacheDir(options?: NativeCacheCoreOptions): string;
export function resolveNativeManagerPathCore(options: NativeManagerCoreOptions): string | null;
export function describeNativeLookupCore(options: NativeManagerCoreOptions): string;
export function ensureNativeManagerInstalledCore(options: EnsureNativeCoreOptions): string | null;
