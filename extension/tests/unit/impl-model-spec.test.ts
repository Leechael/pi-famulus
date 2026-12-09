/**
 * resolveModelSpec pure-function tests (design doc §4.6 model resolution, appendix B).
 */
import { describe, expect, it } from "vitest";
import {
  modelResolutionError,
  resolveModelSpec,
  splitThinkingSuffix,
  type ModelCandidate,
} from "../../src/subagent/model-spec";

const CANDIDATES: ModelCandidate[] = [
  { provider: "anthropic", id: "claude-opus-4-6", name: "Claude Opus 4.6" },
  { provider: "anthropic", id: "claude-haiku-4-5", name: "Claude Haiku 4.5" },
  { provider: "openai", id: "gpt-5.2", name: "GPT-5.2" },
  { provider: "openai", id: "gpt-5.2-mini", name: "GPT-5.2 Mini" },
  { provider: "openrouter", id: "openai/gpt-5.2:exacto" },
];

describe("splitThinkingSuffix", () => {
  it("strips a valid thinking level", () => {
    expect(splitThinkingSuffix("claude-haiku-4-5:high")).toEqual({
      base: "claude-haiku-4-5",
      thinking: "high",
    });
  });
  it("normalizes thinking suffixes regardless of case", () => {
    expect(splitThinkingSuffix("openai:gpt-5.2:HIGH")).toEqual({
      base: "openai:gpt-5.2",
      thinking: "high",
    });
  });
  it("keeps unrecognized suffixes as part of the id", () => {
    expect(splitThinkingSuffix("openai/gpt-5.2:exacto")).toEqual({
      base: "openai/gpt-5.2:exacto",
      thinking: undefined,
    });
  });
  it("accepts every level pi core supports (parity with VALID_THINKING_LEVELS)", () => {
    for (const level of ["off", "minimal", "low", "medium", "high", "xhigh", "max"]) {
      expect(splitThinkingSuffix(`claude-haiku-4-5:${level}`)).toEqual({
        base: "claude-haiku-4-5",
        thinking: level,
      });
    }
  });
  it("ignores trailing/leading colons", () => {
    expect(splitThinkingSuffix(":")).toEqual({ base: ":" });
    expect(splitThinkingSuffix("model:")).toEqual({ base: "model:" });
  });
});

describe("resolveModelSpec", () => {
  it("resolves provider-qualified specs with / separator", () => {
    expect(resolveModelSpec("anthropic/claude-opus-4-6", CANDIDATES)).toEqual({
      ok: true,
      provider: "anthropic",
      id: "claude-opus-4-6",
      thinking: undefined,
    });
  });

  it("resolves provider-qualified specs with : separator", () => {
    expect(resolveModelSpec("openai:gpt-5.2", CANDIDATES)).toEqual({
      ok: true,
      provider: "openai",
      id: "gpt-5.2",
      thinking: undefined,
    });
  });

  it("normalizes an uppercase thinking suffix on a provider-qualified spec", () => {
    expect(resolveModelSpec("openai:gpt-5.2:HIGH", CANDIDATES)).toEqual({
      ok: true,
      provider: "openai",
      id: "gpt-5.2",
      thinking: "high",
    });
  });

  it("resolves a bare id when unique across providers", () => {
    const res = resolveModelSpec("claude-haiku-4-5", CANDIDATES);
    expect(res).toMatchObject({ ok: true, provider: "anthropic" });
  });

  it("rejects an ambiguous bare id with the qualified matches", () => {
    const dupes: ModelCandidate[] = [
      { provider: "a", id: "same" },
      { provider: "b", id: "same" },
    ];
    const res = resolveModelSpec("same", dupes);
    expect(res).toMatchObject({ ok: false, error: "ambiguous" });
    expect((res as { candidates: string[] }).candidates).toEqual(["a/same", "b/same"]);
  });

  it("fuzzy-matches a unique substring of the id, case-insensitively", () => {
    const res = resolveModelSpec("HAIKU", CANDIDATES);
    expect(res).toMatchObject({ ok: true, id: "claude-haiku-4-5" });
  });

  it("fuzzy-matches display names", () => {
    const res = resolveModelSpec("opus 4.6", CANDIDATES);
    expect(res).toMatchObject({ ok: true, id: "claude-opus-4-6" });
  });

  it("reports ambiguity for multi-hit substrings", () => {
    const res = resolveModelSpec("gpt-5.2", CANDIDATES);
    // bare exact hit on openai/gpt-5.2 wins over substring ambiguity
    expect(res).toMatchObject({ ok: true, provider: "openai", id: "gpt-5.2" });
    const res2 = resolveModelSpec("mini", CANDIDATES);
    expect(res2).toMatchObject({ ok: true, id: "gpt-5.2-mini" });
  });

  it("handles ids containing separators (openrouter :exacto)", () => {
    const res = resolveModelSpec("openai/gpt-5.2:exacto", CANDIDATES);
    expect(res).toMatchObject({ ok: true, provider: "openrouter", id: "openai/gpt-5.2:exacto" });
  });

  it("parses thinking suffix together with a fuzzy base", () => {
    const res = resolveModelSpec("haiku:low", CANDIDATES);
    expect(res).toMatchObject({ ok: true, id: "claude-haiku-4-5", thinking: "low" });
  });

  it("no-match lists the full candidate set", () => {
    const res = resolveModelSpec("nonexistent", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect((res as { candidates: string[] }).candidates).toHaveLength(CANDIDATES.length);
  });

  it("empty candidate set yields no-match with empty list", () => {
    expect(resolveModelSpec("anything", [])).toMatchObject({
      ok: false,
      error: "no-match",
      candidates: [],
    });
  });
});

describe("thinking-suffix fallback (pi core parity)", () => {
  it("adapts an unknown suffix when the base resolves, with a warning", () => {
    const res = resolveModelSpec("claude-haiku-4-5:highest", CANDIDATES);
    expect(res).toMatchObject({ ok: true, provider: "anthropic", id: "claude-haiku-4-5" });
    expect(res).not.toHaveProperty("thinking");
    const warning = (res as { warning?: string }).warning ?? "";
    expect(warning).toContain('"highest"');
    expect(warning).toContain("off");
    expect(warning).toContain("max");
    expect(warning.toLowerCase()).toContain("default");
  });

  it("adapts an unknown suffix on provider-qualified specs", () => {
    const res = resolveModelSpec("openai/gpt-5.2:highest", CANDIDATES);
    expect(res).toMatchObject({ ok: true, provider: "openai", id: "gpt-5.2" });
    expect((res as { warning?: string }).warning).toContain('"highest"');
  });

  it("adapts an unknown suffix on a fuzzy base", () => {
    const res = resolveModelSpec("haiku:highest", CANDIDATES);
    expect(res).toMatchObject({ ok: true, id: "claude-haiku-4-5" });
  });

  it("prefers a literal id containing a colon over suffix stripping", () => {
    const res = resolveModelSpec("openai/gpt-5.2:exacto", CANDIDATES);
    expect(res).toMatchObject({
      ok: true,
      provider: "openrouter",
      id: "openai/gpt-5.2:exacto",
    });
    expect((res as { warning?: string }).warning).toBeUndefined();
  });

  it("no-match error names the invalid suffix and the retried base", () => {
    const res = resolveModelSpec("zzz:highest", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    const msg = modelResolutionError("zzz:highest", res as never);
    expect(msg).toContain('":highest"');
    expect(msg).toContain('"zzz"');
  });

  it("does not adapt past a full-spec ambiguity (ambiguity is semantic)", () => {
    const candidates: ModelCandidate[] = [
      { provider: "a", id: "m1", name: "x:foo one" },
      { provider: "b", id: "m2", name: "x:foo two" },
      { provider: "c", id: "x" },
    ];
    const res = resolveModelSpec("x:foo", candidates);
    expect(res).toMatchObject({ ok: false, error: "ambiguous" });
    expect((res as { candidates: string[] }).candidates.sort()).toEqual(["a/m1", "b/m2"]);
    expect(res).not.toHaveProperty("suffixHint");
  });

  it("ambiguous retried base names the dropped suffix in the error", () => {
    const dupes: ModelCandidate[] = [
      { provider: "a", id: "same" },
      { provider: "b", id: "same" },
    ];
    const res = resolveModelSpec("same:highest", dupes);
    expect(res).toMatchObject({ ok: false, error: "ambiguous" });
    const msg = modelResolutionError("same:highest", res as never);
    expect(msg).toContain("ambiguous on the retried base");
    expect(msg).toContain('":highest"');
    expect(msg).toContain('"same"');
    expect(msg).toContain("provider/<id>");
  });

  it("valid suffix with an unknown base fails without a suffix hint", () => {
    const res = resolveModelSpec("zzz:high", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect(res).not.toHaveProperty("suffixHint");
  });

  it("trailing colon does not trigger the suffix retry", () => {
    const res = resolveModelSpec("claude-haiku-4-5:", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect(res).not.toHaveProperty("suffixHint");
  });

  it("provider:id with an unknown id is a hard error, not a suffix retry", () => {
    // Without the guard, the retry reads ":nonexistent" as a thinking suffix,
    // retries the bare provider "openai", and fuzzy-matches the OpenRouter id
    // "openai/gpt-5.2:exacto" — silently swapping in an unrequested model.
    const res = resolveModelSpec("openai:nonexistent", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect(res).not.toHaveProperty("suffixHint");
    expect(res).not.toHaveProperty("warning");
  });

  it("provider:<valid thinking> is a hard no-match, not a thinking split", () => {
    // off/max are newly recognized levels; without the provider-separator
    // check BEFORE splitThinkingSuffix they bypass the retry guard, and
    // matchBase("openai") unique-fuzzy-matches the OpenRouter id.
    for (const spec of ["openai:off", "openai:max"]) {
      const res = resolveModelSpec(spec, CANDIDATES);
      expect(res, spec).toMatchObject({ ok: false, error: "no-match" });
      expect(res, spec).not.toHaveProperty("thinking");
      expect(res, spec).not.toHaveProperty("warning");
      expect(res, spec).not.toHaveProperty("suffixHint");
    }
  });

  it("bare id with a valid thinking suffix still resolves (gpt-5.2:off)", () => {
    const res = resolveModelSpec("gpt-5.2:off", CANDIDATES);
    expect(res).toMatchObject({
      ok: true,
      provider: "openai",
      id: "gpt-5.2",
      thinking: "off",
    });
  });

  it("provider:id:thinking still resolves (openai:gpt-5.2:off)", () => {
    const res = resolveModelSpec("openai:gpt-5.2:off", CANDIDATES);
    expect(res).toMatchObject({
      ok: true,
      provider: "openai",
      id: "gpt-5.2",
      thinking: "off",
    });
  });

  it("provider:id with an unknown id fails even when the provider has one model", () => {
    const res = resolveModelSpec("openrouter:bogus", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect(res).not.toHaveProperty("suffixHint");
  });

  it("provider-separator detection is case-insensitive", () => {
    // matchBase's qualified check is exact-case, so OpenAI:gpt-5.2 already
    // hard-fails; the guard must not then strip ":nonexistent" / ":off" and
    // fuzzy-match an unrelated id just because the provider casing differs.
    for (const spec of ["OpenAI:nonexistent", "OpenAI:off"]) {
      const res = resolveModelSpec(spec, CANDIDATES);
      expect(res, spec).toMatchObject({ ok: false, error: "no-match" });
      expect(res, spec).not.toHaveProperty("warning");
      expect(res, spec).not.toHaveProperty("thinking");
    }
  });

  it("openai:high does not fuzzy-match an OpenRouter model", () => {
    const res = resolveModelSpec("openai:high", CANDIDATES);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect(res).not.toHaveProperty("provider", "openrouter");
  });

  it("openai:nonexistent is a hard no-match when openai is only an OpenRouter id prefix", () => {
    // Scoped whitelist omits the openai provider; the OpenRouter id still
    // contains "openai", so a retry of the bare prefix would unique-fuzzy-match
    // it. Nested id prefixes count as known providers so the separator holds.
    const scoped: ModelCandidate[] = [
      { provider: "openrouter", id: "openai/gpt-5.2:exacto" },
    ];
    const res = resolveModelSpec("openai:nonexistent", scoped);
    expect(res).toMatchObject({ ok: false, error: "no-match" });
    expect(res).not.toHaveProperty("warning");
    expect(res).not.toHaveProperty("suffixHint");
  });

  it("provider:id:<unknown suffix> still adapts (the last colon is not the separator)", () => {
    const res = resolveModelSpec("openai:gpt-5.2:highest", CANDIDATES);
    expect(res).toMatchObject({ ok: true, provider: "openai", id: "gpt-5.2" });
    expect((res as { warning?: string }).warning).toContain('"highest"');
  });

  it("ambiguous retried base reports the ambiguity, not the raw no-match", () => {
    const dupes: ModelCandidate[] = [
      { provider: "a", id: "same" },
      { provider: "b", id: "same" },
    ];
    const res = resolveModelSpec("same:highest", dupes);
    expect(res).toMatchObject({ ok: false, error: "ambiguous" });
    expect((res as { candidates: string[] }).candidates).toEqual(["a/same", "b/same"]);
  });
});

describe("modelResolutionError", () => {
  function failureMessage(spec: string, candidates = CANDIDATES): string {
    const res = resolveModelSpec(spec, candidates);
    if (res.ok) throw new Error(`Expected ${spec} not to resolve`);
    return modelResolutionError(spec, res);
  }

  it("suggests a one-edit typo without resolving it or dumping the registry", () => {
    const candidates = [
      { provider: "deepseek", id: "deepseek-flash" },
      { provider: "opencode-go", id: "deepseek-v4.1-flash" },
    ];
    expect(failureMessage("opencode-go/deepseek-v41-flash", candidates)).toBe(
      'model spec "opencode-go/deepseek-v41-flash" matched nothing. Did you mean opencode-go/deepseek-v4.1-flash?',
    );
  });

  it("names the exact id under a different provider when the requested provider is unavailable", () => {
    expect(failureMessage("opencode-zen/minimax-m4", [
      { provider: "opencode-go", id: "minimax-m3" },
      { provider: "opencode-go", id: "minimax-m4" },
      { provider: "openai", id: "gpt-5.2" },
    ])).toBe(
      'model spec "opencode-zen/minimax-m4" matched nothing. Provider "opencode-zen" is not available in this session. That id is selectable in this session as opencode-go/minimax-m4.',
    );
  });

  // Regression: an available provider can still be the wrong home for an exact id.
  it("explicitly names exact ids elsewhere even when the requested provider is available", () => {
    const candidates = [
      { provider: "opencode-go", id: "gpt-6.1-sol" },
      { provider: "openai", id: "gpt-6.2-sol" },
      { provider: "openai-codex", id: "gpt-6.2-sol" },
      { provider: "openai", id: "gpt-6.3-sol" },
    ];
    const spec = "opencode-go/gpt-6.2-sol";
    const msg = failureMessage(spec, candidates);
    expect(msg).toBe(
      'model spec "opencode-go/gpt-6.2-sol" matched nothing. That id is selectable in this session as ' +
      'openai-codex/gpt-6.2-sol, openai/gpt-6.2-sol.',
    );
    expect(resolveModelSpec(spec, candidates)).toMatchObject({
      ok: false, error: "no-match", candidates: candidates.map((c) => `${c.provider}/${c.id}`),
    });
  });

  // Invariant: explicit exact-id diagnostics obey the same output bound.
  it("bounds exact-id homes and reports omitted providers", () => {
    const candidates = [
      { provider: "p0", id: "different" },
      ...Array.from({ length: 8 }, (_, i) => ({ provider: `p${i + 1}`, id: "model-abc" })),
    ];
    expect(failureMessage("p0/model-abc", candidates)).toBe(
      'model spec "p0/model-abc" matched nothing. That id is selectable in this session as ' +
      'p1/model-abc, p2/model-abc, p3/model-abc, p4/model-abc, p5/model-abc, … and 3 more equally close.',
    );
  });

  it("reports zero selectable models when the provider is known only as an id namespace", () => {
    const candidates = [{ provider: "openrouter", id: "openai/gpt-5.2:exacto" }];
    expect(failureMessage("OpenAI:nonexistent", candidates)).toBe(
      'model spec "OpenAI:nonexistent" matched nothing. Provider "OpenAI" has no selectable models in this session. 1 selectable model. Use subagent({action:"models"}) to list selectable models.',
    );
  });

  it("no-match message points at action:models when no model is close", () => {
    expect(failureMessage("zzz")).toBe(
      'model spec "zzz" matched nothing. 5 selectable models. Use subagent({action:"models"}) to list selectable models.',
    );
  });

  it("keeps all cutoff-distance ties across providers, putting the requested provider first", () => {
    const candidates = [
      { provider: "abcdmodelhub", id: "gpt-5.6-luna" },
      { provider: "modelhub", id: "gpt-5.6-lune" },
      { provider: "abcmodelhub", id: "gpt-5.6-luna" },
      { provider: "xmodelhub", id: "gpt-5.6-luna" },
      { provider: "modelhub", id: "gpt-5.6-luna" },
    ];
    expect(failureMessage("modelhub/gpt5.6-luna", candidates)).toBe(
      'model spec "modelhub/gpt5.6-luna" matched nothing. Did you mean ' +
      "modelhub/gpt-5.6-luna, xmodelhub/gpt-5.6-luna, abcmodelhub/gpt-5.6-luna, abcdmodelhub/gpt-5.6-luna?",
    );
  });

  it("caps tied suggestions at five labels and counts equally close omissions", () => {
    const candidates = Array.from({ length: 8 }, (_, i) => ({
      provider: `p${i}`, id: "model-abc",
    }));
    const spec = "p0/model-abx";
    expect(resolveModelSpec(spec, candidates)).toMatchObject({
      ok: false, error: "no-match", candidates: candidates.map((c) => `${c.provider}/${c.id}`),
    });
    expect(failureMessage(spec, candidates)).toBe(
      'model spec "p0/model-abx" matched nothing. Did you mean ' +
      'p0/model-abc, p1/model-abc, p2/model-abc, p3/model-abc, p4/model-abc, … and 3 more equally close?',
    );
  });

  // Regression: family completions must outrank nearby version numbers.
  it("suggests the requested provider-qualified family without resolving the prefix", () => {
    const candidates = [
      "gpt-5.1", "gpt-5.2", "gpt-5.4", "gpt-5.5",
      "gpt-5.6-sol", "gpt-5.6-luna", "gpt-5.6-terra", "gpt-5.6-cyber",
    ].map((id) => ({ provider: "openai", id }));
    expect(resolveModelSpec("openai/gpt-5.6", candidates)).toMatchObject({
      ok: false, error: "no-match",
    });
    expect(failureMessage("openai/gpt-5.6", candidates)).toBe(
      'model spec "openai/gpt-5.6" matched nothing. Did you mean ' +
      'openai/gpt-5.6-sol, openai/gpt-5.6-luna, openai/gpt-5.6-cyber, openai/gpt-5.6-terra?',
    );
  });

  // Target behavior: prefix, contained family, then edit-distance alternatives.
  it("ranks family completions case-insensitively, including nested ids", () => {
    expect(failureMessage("openrouter/GPT-5.6", [
      { provider: "openrouter", id: "gpt-5.5" },
      { provider: "openrouter", id: "openai/gpt-5.6-sol" },
      { provider: "openrouter", id: "gpt-5.6-luna" },
    ])).toBe(
      'model spec "openrouter/GPT-5.6" matched nothing. Did you mean ' +
      'openrouter/gpt-5.6-luna, openrouter/openai/gpt-5.6-sol, openrouter/gpt-5.5?',
    );
  });

  // Regression: adding family ranking must not bury the distance-one typo fix.
  it.each([
    ["opencode-go/deepseek-v41-flash", "deepseek-v4.1-flash"],
    ["opencode-go/deepseek-v4.1-flsh", "deepseek-v4.1-flash"],
    ["opencode-go/gpt5.6-luna", "gpt-5.6-luna"],
    ["opencode-go/deepseek-v41-flash:high", "deepseek-v4.1-flash"],
  ])("keeps the distance-one correction first for %s", (spec, expectedId) => {
    const candidates = [
      { provider: "openai", id: "gpt-5.6-luna" },
      { provider: "opencode-go", id: "gpt-5.6-lune" },
      { provider: "opencode-go", id: "gpt-5.6-luna" },
      { provider: "opencode-go", id: "deepseek-v4.1-flush" },
      { provider: "opencode-go", id: "deepseek-v4.1-flash" },
    ];
    expect(resolveModelSpec(spec, candidates)).toMatchObject({ ok: false, error: "no-match" });
    expect(failureMessage(spec, candidates)).toContain(`Did you mean opencode-go/${expectedId},`);
  });

  it("allows two edits on a long id, but not one edit on a two-character id", () => {
    expect(failureMessage("deepsek-v41-flash", [
      { provider: "opencode-go", id: "deepseek-v4.1-flash" },
    ])).toContain("Did you mean opencode-go/deepseek-v4.1-flash?");
    expect(failureMessage("xy", [{ provider: "openai", id: "xz" }])).toContain(
      '1 selectable model. Use subagent({action:"models"})',
    );
  });

  it("reports an empty candidate set without suggestions", () => {
    expect(failureMessage("anything", [])).toBe(
      'model spec "anything" matched nothing. 0 selectable models. Use subagent({action:"models"}) to list selectable models.',
    );
  });

  it("scores the id without the valid thinking suffix after a provider separator", () => {
    expect(failureMessage("openai:gpt-5.2-mni:HIGH")).toBe(
      'model spec "openai:gpt-5.2-mni:HIGH" matched nothing. Did you mean openai/gpt-5.2-mini?',
    );
  });

  it("keeps later separators within the id when the provider uses a colon", () => {
    expect(failureMessage("openrouter:openai/gpt-5.2-mni", [
      { provider: "openrouter", id: "openai/gpt-5.2-mini" },
    ])).toBe(
      'model spec "openrouter:openai/gpt-5.2-mni" matched nothing. Did you mean openrouter/openai/gpt-5.2-mini?',
    );
  });

  it("keeps the suffix hint while suggesting a correction for the retried base", () => {
    expect(failureMessage("openai/gpt-5.2-mni:highest")).toBe(
      'model spec "openai/gpt-5.2-mni:highest" matched nothing. ' +
      '(":highest" is not a valid thinking level (valid: off, minimal, low, medium, high, xhigh, max); ' +
      'retried without it as "openai/gpt-5.2-mni") Did you mean openai/gpt-5.2-mini?',
    );
  });

  it("keeps ambiguity matches in candidate order without suggesting near misses", () => {
    const candidates = [
      { provider: "b", id: "same" },
      { provider: "a", id: "same" },
      { provider: "c", id: "some" },
    ];
    expect(failureMessage("same", candidates)).toBe(
      'model spec "same" is ambiguous (matches: b/same, a/same). Qualify with "provider/<id>".',
    );
  });

  it("ambiguous message suggests provider qualification", () => {
    const dupes: ModelCandidate[] = [
      { provider: "a", id: "x" },
      { provider: "b", id: "x" },
    ];
    const msg = modelResolutionError("x", resolveModelSpec("x", dupes) as never);
    expect(msg).toContain("ambiguous");
    expect(msg).toContain("provider/<id>");
  });
});
