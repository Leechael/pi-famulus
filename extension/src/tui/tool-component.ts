import { fitLines } from "./pi-tui-load";
export { statusGlyph } from "../status-glyph.ts";

function renderToolLines(lines: string[], width: number): string[] {
  const limit = Math.max(1, width);
  const out: string[] = [];
  for (const line of lines) out.push(...fitLines(line, limit));
  return out.length > 0 ? out : [""];
}

export function toolComponent(lines: string[]): { render(width: number): string[]; invalidate(): void } {
  return {
    render(width: number) {
      return renderToolLines(lines, width);
    },
    invalidate() {},
  };
}
