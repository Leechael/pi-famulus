/**
 * Fuzzy model spec resolution (design doc §4.6 "model resolution", appendix B).
 *
 * Pure and pi-free: candidates are plain {provider, id, name} records so the
 * resolver is testable without a ModelRegistry. The caller decides the
 * candidate set (scopedModels whitelist when non-empty, else all available).
 *
 * Spec grammar: `[provider/|provider:]id[:thinking]`
 *   - thinking suffix: one of VALID_THINKING_LEVELS (pi core parity;
 *     src/thinking-levels.ts is the single source of truth). Unrecognized
 *     suffixes are NOT silently kept in the id: when the full spec fails to
 *     match, the resolver retries without the trailing ":suffix" and adapts
 *     with a warning — the same semantics as pi's
 *     parseModelPattern(allowInvalidThinkingLevelFallback). The retry only
 *     fires on a full-spec no-match, so literal ids whose trailing ':segment'
 *     is not a valid level (OpenRouter ":exacto") still win at exact match.
 *     Note the converse: an id literally ending in a valid level (":high")
 *     is read as a thinking override, never as a literal id.
 *     A "provider:id" separator is never a thinking suffix: when the
 *     trailing ':' is the spec's first separator and its prefix is a known
 *     provider (case-insensitive; candidate.provider or the first '/' segment
 *     of candidate.id), the colon is left in the base ("openai:off" /
 *     "openai:max" / "openai:nonexistent" stay hard no-matches). Detection
 *     runs before valid-level splitting so a recognized level cannot bypass
 *     the guard. Bare "gpt-5.2:off" and "openai:gpt-5.2:off" still split.
 *   - provider prefix: "provider/id" or "provider:id" both accepted
 *   - bare id: exact unique match, else case-insensitive substring on id/name
 */

export interface ModelCandidate {
  provider: string;
  id: string;
  name?: string;
}

export type ModelResolution =
  | { ok: true; provider: string; id: string; thinking?: string; warning?: string }
  | {
      ok: false;
      error: "no-match" | "ambiguous";
      candidates: string[];
      thinking?: string;
      /** Set when a trailing ":suffix" was stripped and retried unsuccessfully. */
      suffixHint?: string;
    };

/**
 * Thinking levels pi core accepts — re-exported from the single source of
 * truth (src/thinking-levels.ts) for convenience of resolver callers.
 */
export { VALID_THINKING_LEVELS } from "../thinking-levels.ts";
import { VALID_THINKING_LEVELS } from "../thinking-levels.ts";

const THINKING_LEVELS = new Set<string>(VALID_THINKING_LEVELS);

function label(c: ModelCandidate): string {
  return `${c.provider}/${c.id}`;
}

/** Strip a trailing ":<thinking>" when it is a valid level. */
export function splitThinkingSuffix(spec: string): { base: string; thinking?: string } {
  const idx = spec.lastIndexOf(":");
  if (idx <= 0 || idx === spec.length - 1) return { base: spec };
  const suffix = spec.slice(idx + 1).toLowerCase();
  if (!THINKING_LEVELS.has(suffix)) return { base: spec };
  return { base: spec.slice(0, idx), thinking: suffix };
}

function splitProviderPrefix(spec: string): { provider: string; id: string } | null {
  // "provider/id" or "provider:id" — first separator wins; the remainder may
  // itself contain separators (model ids with colons, e.g. ":exacto").
  for (const sep of ["/", ":"]) {
    const idx = spec.indexOf(sep);
    if (idx > 0 && idx < spec.length - 1) {
      return { provider: spec.slice(0, idx), id: spec.slice(idx + 1) };
    }
  }
  return null;
}

/**
 * Provider names the separator guard recognizes: each candidate's `provider`
 * field, plus the first `/` segment of its id. OpenRouter ids look like
 * `openai/gpt-5.2:exacto`; if the scoped whitelist omits the openai provider
 * itself, that nested prefix still has to count, or `openai:nonexistent`
 * retries as `openai` and unique-fuzzy-matches the OpenRouter id.
 */
function knownProviders(candidates: ModelCandidate[]): string[] {
  const out: string[] = [];
  for (const c of candidates) {
    out.push(c.provider);
    const slash = c.id.indexOf("/");
    if (slash > 0) out.push(c.id.slice(0, slash));
  }
  return out;
}

/**
 * True when the ':' at `idx` is the "provider:id" separator rather than a
 * thinking suffix: it is the spec's first separator and the text before it
 * names a known provider (case-insensitive). Stripping it would retry the
 * bare provider name, which fuzzy-matches unrelated ids (e.g.
 * "openai:nonexistent" → the OpenRouter id "openai/gpt-5.2:exacto") and
 * silently drops the requested id.
 */
function isProviderSeparator(spec: string, idx: number, providers: readonly string[]): boolean {
  const provider = spec.slice(0, idx);
  if (/[/:]/.test(provider)) return false;
  const needle = provider.toLowerCase();
  return providers.some((p) => p.toLowerCase() === needle);
}

/** The three matching rules, shared by both resolution passes. */
function matchBase(base: string, candidates: ModelCandidate[]): ModelResolution {
  if (base.length === 0) {
    return { ok: false, error: "no-match", candidates: candidates.map(label) };
  }

  // 1) provider-qualified exact match
  const qualified = splitProviderPrefix(base);
  if (qualified) {
    const hit = candidates.find(
      (c) => c.provider === qualified.provider && c.id === qualified.id,
    );
    if (hit) return { ok: true, provider: hit.provider, id: hit.id };
    // Fall through: maybe the whole thing is a bare id containing a separator.
  }

  // 2) bare-id exact match (must be unique across providers)
  const exact = candidates.filter((c) => c.id === base);
  if (exact.length === 1) {
    return { ok: true, provider: exact[0].provider, id: exact[0].id };
  }
  if (exact.length > 1) {
    return { ok: false, error: "ambiguous", candidates: exact.map(label) };
  }

  // 3) case-insensitive substring on id or display name
  const needle = base.toLowerCase();
  const fuzzy = candidates.filter(
    (c) =>
      c.id.toLowerCase().includes(needle) ||
      (c.name !== undefined && c.name.toLowerCase().includes(needle)),
  );
  if (fuzzy.length === 1) {
    return { ok: true, provider: fuzzy[0].provider, id: fuzzy[0].id };
  }
  if (fuzzy.length > 1) {
    return { ok: false, error: "ambiguous", candidates: fuzzy.map(label) };
  }
  return { ok: false, error: "no-match", candidates: candidates.map(label) };
}

export function resolveModelSpec(spec: string, candidates: ModelCandidate[]): ModelResolution {
  const trimmed = spec.trim();
  const providers = knownProviders(candidates);
  const lastColon = trimmed.lastIndexOf(":");
  // Known-provider / first-colon detection runs BEFORE valid thinking-suffix
  // splitting. Otherwise a recognized level (off/max, newly in this PR's
  // parity list) strips the separator, matchBase("openai") fuzzy-matches an
  // unrelated id, and the retry guard at the bottom never sees the spec.
  const skipThinkingSplit =
    lastColon > 0 &&
    lastColon < trimmed.length - 1 &&
    isProviderSeparator(trimmed, lastColon, providers);
  const { base, thinking } = skipThinkingSplit
    ? { base: trimmed, thinking: undefined }
    : splitThinkingSuffix(trimmed);
  const first = matchBase(base, candidates);
  if (first.ok || thinking !== undefined || first.error === "ambiguous") {
    // Success, a valid thinking suffix, or an ambiguity: all final. Ambiguity
    // is semantic, not syntax — report it instead of adapting past it.
    return { ...first, thinking };
  }

  // Unknown trailing ":suffix" on a no-match: mirror pi core's
  // parseModelPattern(allowInvalidThinkingLevelFallback) — strip the suffix,
  // retry, and adapt with a warning instead of failing the whole call. The
  // retry only fires when the full spec matched nothing, so literal ids
  // containing a colon (OpenRouter ":exacto") are unaffected.
  const idx = trimmed.lastIndexOf(":");
  if (idx <= 0 || idx === trimmed.length - 1) return first;
  if (isProviderSeparator(trimmed, idx, providers)) return first;
  const suffix = trimmed.slice(idx + 1);
  const retriedBase = trimmed.slice(0, idx);
  const retried = matchBase(retriedBase, candidates);
  if (retried.ok) {
    return {
      ...retried,
      warning:
        `unknown thinking level "${suffix}" in model spec "${trimmed}"; ` +
        `using the model's default thinking ` +
        `(valid levels: ${VALID_THINKING_LEVELS.join(", ")})`,
    };
  }
  return {
    ...retried,
    suffixHint:
      `":${suffix}" is not a valid thinking level ` +
      `(valid: ${VALID_THINKING_LEVELS.join(", ")}); ` +
      `retried without it as "${retriedBase}"`,
  };
}

function levenshtein(a: string, b: string): number {
  const row = Array.from({ length: b.length + 1 }, (_, i) => i);
  for (let i = 1; i <= a.length; i++) {
    let diagonal = row[0];
    row[0] = i;
    for (let j = 1; j <= b.length; j++) {
      const above = row[j];
      row[j] = Math.min(
        above + 1, row[j - 1] + 1, diagonal + (a[i - 1] === b[j - 1] ? 0 : 1),
      );
      diagonal = above;
    }
  }
  return row[b.length];
}

function modelSuggestions(
  id: string, provider: string | undefined, candidates: ModelCandidate[],
): { labels: string[]; omitted: number } {
  const needle = id.toLowerCase();
  const preferred = provider?.toLowerCase();
  const fullNeedle = preferred === undefined ? undefined : `${preferred}/${needle}`;
  // As for task-id near misses (manager/src/client.rs), two edits cover common
  // typos. Allow at most one edit per three input characters so short ids
  // don't generate suggestions that rewrite most of the name.
  const maxEdits = Math.min(2, Math.floor(needle.length / 3));
  const ranked = candidates.flatMap((c) => {
    const candidateId = c.id.toLowerCase();
    // A qualified family prefix does not resolve as an id substring. Keep
    // completions ahead of nearby version-number typos in diagnostics only.
    const familyRank = needle.length === 0 ? undefined
      : candidateId === needle ? 0
      : candidateId.startsWith(needle) ? 1
      : candidateId.includes(needle) ? 2
      : undefined;
    let rank = familyRank;
    if (rank === undefined) {
      if (Math.abs(candidateId.length - needle.length) > maxEdits) return [];
      const distance = levenshtein(needle, candidateId);
      if (distance > maxEdits) return [];
      rank = 3 + distance;
    }
    const fullLabel = label(c);
    return [{
      label: fullLabel,
      rank,
      providerPenalty: c.provider.toLowerCase() === preferred ? 0 : 1,
      labelDistance: fullNeedle === undefined ? 0 : levenshtein(fullNeedle, fullLabel.toLowerCase()),
    }];
  });
  ranked.sort((a, b) =>
    a.rank - b.rank ||
    a.providerPenalty - b.providerPenalty ||
    a.labelDistance - b.labelDistance ||
    (a.label < b.label ? -1 : a.label > b.label ? 1 : 0)
  );
  // Three suggestions by default; retain equal-closeness ties up to a hard
  // limit so large catalogs cannot flood the error. Account for omitted ties.
  const cutoff = ranked[2]?.rank ?? Infinity;
  const close = ranked.filter((c) => c.rank <= cutoff);
  const labels = close.slice(0, 5).map((c) => c.label);
  return { labels, omitted: close.length - labels.length };
}

/** Render a resolution failure as an actionable error message. */
export function modelResolutionError(spec: string, res: ModelResolution & { ok: false }): string {
  const hint = res.suffixHint ? ` (${res.suffixHint})` : "";
  if (res.error === "ambiguous") {
    const list = res.candidates.slice(0, 20).join(", ");
    const more = res.candidates.length > 20 ? `, … +${res.candidates.length - 20} more` : "";
    // With a suffixHint the ambiguity belongs to the retried base, not the
    // full spec — say so, and name the dropped suffix either way.
    return (
      (res.suffixHint
        ? `model spec "${spec}" is ambiguous on the retried base`
        : `model spec "${spec}" is ambiguous`) +
      ` (matches: ${list}${more}).${hint} ` +
      `Qualify with "provider/<id>".`
    );
  }

  const trimmed = spec.trim();
  // Score the base the resolver actually tried, respecting its separator guard.
  const base = res.thinking !== undefined || res.suffixHint
    ? trimmed.slice(0, trimmed.lastIndexOf(":"))
    : trimmed;
  // For diagnostics the first separator identifies the requested provider;
  // later separators can be part of its model id.
  const sep = base.search(/[/:]/);
  const provider = sep > 0 && sep < base.length - 1 ? base.slice(0, sep) : undefined;
  const id = provider === undefined ? base : base.slice(sep + 1);
  const candidates = res.candidates.map((fullLabel) => {
    const slash = fullLabel.indexOf("/");
    return { provider: fullLabel.slice(0, slash), id: fullLabel.slice(slash + 1) };
  });
  let providerHint = "";
  let suggestionCandidates = candidates;
  let exactIdElsewhere = false;
  if (provider !== undefined) {
    const requested = provider.toLowerCase();
    const matchesProvider = (p: string) => p.toLowerCase() === requested;
    if (!candidates.some((c) => matchesProvider(c.provider))) {
      // A nested id namespace is recognized by the separator guard, but it
      // does not make any models selectable directly under that provider.
      providerHint = knownProviders(candidates).some(matchesProvider)
        ? `Provider "${provider}" has no selectable models in this session. `
        : `Provider "${provider}" is not available in this session. `;
    }
    // The requested provider can be selectable yet not carry this exact id.
    // Name its selectable homes explicitly instead of suggesting other ids.
    const exact = candidates.filter((c) => c.id === id && !matchesProvider(c.provider));
    if (exact.length > 0) {
      suggestionCandidates = exact;
      exactIdElsewhere = true;
    }
  }
  const suggestions = modelSuggestions(id, provider, suggestionCandidates);
  const prefix = `model spec "${spec}" matched nothing.${hint} ${providerHint}`;
  if (suggestions.labels.length > 0) {
    const more = suggestions.omitted > 0 ? `, … and ${suggestions.omitted} more equally close` : "";
    const list = `${suggestions.labels.join(", ")}${more}`;
    return exactIdElsewhere
      ? `${prefix}That id is selectable in this session as ${list}.`
      : `${prefix}Did you mean ${list}?`;
  }
  const count = candidates.length;
  return `${prefix}${count} selectable model${count === 1 ? "" : "s"}. ` +
    `Use subagent({action:"models"}) to list selectable models.`;
}
