// @vitest-environment node
/** composeModelProfilePatch — the core's Model tier and Reasoning effort picks
 *  reach the persona's `model_profile`, not only the build intent's prose.
 *
 *  Before it, the picks reached the build as one line of text ("Model tier:
 *  ...; reasoning effort: ...") and the build sets `model_profile` only from a
 *  single use case's `model_override`, so an Opus / high pick could promote a
 *  persona running on whatever the build happened to choose. */
import { describe, it, expect } from "vitest";
import { DEFAULT_EFFORT } from "@/lib/models/modelCatalog";
import { DEFAULT_CORE_MODEL, composeModelProfilePatch } from "../composeCoreProfile";

const parse = (s: string | null) => (s === null ? null : (JSON.parse(s) as Record<string, unknown>));

describe("composeModelProfilePatch", () => {
  it("an untouched core writes nothing, so the build's own choice stands", () => {
    expect(composeModelProfilePatch({ model: DEFAULT_CORE_MODEL, effort: DEFAULT_EFFORT }, null)).toBeNull();
    expect(
      composeModelProfilePatch({ model: DEFAULT_CORE_MODEL, effort: DEFAULT_EFFORT }, '{"model":"haiku"}'),
    ).toBeNull();
  });

  it("a configured tier and effort become the profile's model and effort", () => {
    expect(parse(composeModelProfilePatch({ model: "opus", effort: "high" }, null))).toEqual({
      model: "opus",
      provider: "anthropic",
      effort: "high",
    });
  });

  it("a non-default effort alone still writes, with the default tier", () => {
    expect(parse(composeModelProfilePatch({ model: DEFAULT_CORE_MODEL, effort: "xhigh" }, ""))).toEqual({
      model: DEFAULT_CORE_MODEL,
      provider: "anthropic",
      effort: "xhigh",
    });
  });

  it("overrides the build's model but keeps the rest of the stored profile", () => {
    const merged = parse(
      composeModelProfilePatch(
        { model: "haiku", effort: "low" },
        '{"model":"claude-sonnet-5-5","prompt_cache_policy":"long","effort":"medium"}',
      ),
    );
    expect(merged).toEqual({ model: "haiku", provider: "anthropic", effort: "low", prompt_cache_policy: "long" });
  });

  it("leaves a non-Anthropic route alone", () => {
    expect(
      composeModelProfilePatch({ model: "opus", effort: "high" }, '{"model":"llama3","provider":"ollama"}'),
    ).toBeNull();
  });

  it("replaces an unparseable stored profile", () => {
    expect(parse(composeModelProfilePatch({ model: "opus", effort: "high" }, "{not json"))).toEqual({
      model: "opus",
      provider: "anthropic",
      effort: "high",
    });
  });
});
