import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import {
  describeNativeLookupCore,
  ensureNativeManagerInstalledCore,
  nativeCacheDir as nativeCacheDirCore,
  nativePackageName,
  resolveNativeManagerPathCore,
} from "./native-manager-core.js";

const modulePath = fileURLToPath(import.meta.url);
const packageVersion = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")).version;
const resolveInstalled = createRequire(import.meta.url).resolve;

export { nativePackageName };

export function nativeCacheDir(options = {}) {
  return nativeCacheDirCore({ version: packageVersion, ...options });
}

export function resolveNativeManagerPath(options = {}) {
  return resolveNativeManagerPathCore({
    defaultFrom: modulePath,
    resolveInstalled,
    version: packageVersion,
    ...options,
  });
}

export function describeNativeLookup(options = {}) {
  return describeNativeLookupCore({
    defaultFrom: modulePath,
    resolveInstalled,
    version: packageVersion,
    ...options,
  });
}

export function ensureNativeManagerInstalled(options = {}) {
  return ensureNativeManagerInstalledCore({
    defaultFrom: modulePath,
    resolveInstalled,
    version: packageVersion,
    ...options,
  });
}
