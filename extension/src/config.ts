import { describeNativeLookup, resolveNativeManagerPath } from "./native-manager.js";
import {
  describeManagerSearchWith,
  getFamulusHome,
  resolveManagerPathWith,
  type FamulusConfig,
} from "./config-core";

export * from "./config-core";

export function describeManagerSearch(
  config: FamulusConfig,
  home: string = getFamulusHome(),
  env: NodeJS.ProcessEnv = process.env,
): string {
  return describeManagerSearchWith(config, home, env, () => describeNativeLookup());
}

export function resolveManagerPath(
  config: FamulusConfig,
  home: string = getFamulusHome(),
  env: NodeJS.ProcessEnv = process.env,
): string | null {
  return resolveManagerPathWith(config, home, env, () => resolveNativeManagerPath());
}
