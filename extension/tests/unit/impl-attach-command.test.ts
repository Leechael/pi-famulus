import { describe, expect, it } from "vitest";
import { attachChildCompletions, resolveAttachChildId } from "../../src/tui/attach-command";

const children = [
  { childId: "ch_old", name: "scout" },
  { childId: "ch_new", name: "scout" },
  { childId: "ch_anon" },
  { childId: "ch_writer", name: "writer" },
];

describe("attach command resolution", () => {
  it("autocompletes hosted children as name (childId)", () => {
    expect(attachChildCompletions(children)).toEqual([
      { value: "scout", label: "scout (ch_old)" },
      { value: "scout", label: "scout (ch_new)" },
      { value: "ch_anon", label: "ch_anon" },
      { value: "writer", label: "writer (ch_writer)" },
    ]);
  });

  it("resolves by childId and by most-recent name", () => {
    expect(resolveAttachChildId(children, "ch_writer")).toBe("ch_writer");
    expect(resolveAttachChildId(children, "writer")).toBe("ch_writer");
    expect(resolveAttachChildId(children, "scout")).toBe("ch_new");
    expect(resolveAttachChildId(children, "missing")).toBeUndefined();
    expect(resolveAttachChildId(children, "")).toBeUndefined();
  });
});
