/**
 * The local bash fallback used to keep every output chunk, Buffer.concat them
 * on exit, and writeFileSync the whole string: at 250MB of output that blocked
 * the event loop for ~5.6s and grew RSS to ~2GB. BoundedOutput keeps only a
 * bounded tail in memory and streams the full output to a temp file.
 */
import { readFileSync, rmSync, statSync } from "node:fs";
import { PassThrough } from "node:stream";
import { afterEach, describe, expect, it } from "vitest";
import { BoundedOutput } from "../../src/bounded-output";

const spills: string[] = [];
function track<T extends { fullOutputPath?: string }>(r: T): T {
  if (r.fullOutputPath) spills.push(r.fullOutputPath);
  return r;
}

/**
 * Wait until `predicate` has held for `stableMs` in a row, or the timeout
 * lapses. Spill writes drain on the libuv pool, so the release is asynchronous.
 */
async function settles(predicate: () => boolean, stableMs = 50, timeoutMs = 2_000): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  let since = 0;
  while (Date.now() < deadline) {
    if (!predicate()) {
      since = 0;
    } else {
      if (since === 0) since = Date.now();
      if (Date.now() - since >= stableMs) return true;
    }
    await new Promise((resolve) => setTimeout(resolve, 5));
  }
  return predicate();
}

describe("BoundedOutput", () => {
  afterEach(() => {
    for (const path of spills.splice(0)) rmSync(path, { force: true });
  });

  it("returns small output whole, without a spill file", async () => {
    const o = new BoundedOutput({ maxBytes: 100, maxLines: 10, tailBytes: 1000 });
    o.append(Buffer.from("a\nb\n"));
    const r = track(await o.finish());
    expect(r).toMatchObject({ text: "a\nb\n", headDropped: false, totalBytes: 4, totalLines: 3 });
    expect(r.fullOutputPath).toBeUndefined();
  });

  it("bounds memory to the tail and spills the full output to a file", async () => {
    const o = new BoundedOutput({ maxBytes: 50, maxLines: 1000, tailBytes: 64 });
    let full = "";
    for (let i = 0; i < 500; i++) {
      const line = `line ${i}\n`;
      full += line;
      o.append(Buffer.from(line));
    }
    const r = track(await o.finish());
    expect(r.headDropped).toBe(true);
    expect(Buffer.byteLength(r.text)).toBeLessThanOrEqual(64);
    expect(full.endsWith(r.text)).toBe(true);
    expect(r.totalBytes).toBe(Buffer.byteLength(full));
    expect(r.totalLines).toBe(full.split("\n").length);
    expect(readFileSync(r.fullOutputPath!, "utf8")).toBe(full);
  });

  it("spills on line count even under the byte limit", async () => {
    const o = new BoundedOutput({ maxBytes: 1e6, maxLines: 3, tailBytes: 1e6 });
    o.append(Buffer.from("1\n2\n3\n4\n"));
    const r = track(await o.finish());
    expect(readFileSync(r.fullOutputPath!, "utf8")).toBe("1\n2\n3\n4\n");
  });

  it("never starts the tail mid UTF-8 character", async () => {
    const o = new BoundedOutput({ maxBytes: 10, maxLines: 100, tailBytes: 7 });
    o.append(Buffer.from("ééééééééé"));
    const r = track(await o.finish());
    expect(r.text).not.toContain("\uFFFD");
    expect(/^é+$/.test(r.text)).toBe(true);
  });

  it("pauses attached sources while the spill file drains", async () => {
    const o = new BoundedOutput({ maxBytes: 10, maxLines: 100, tailBytes: 64 });
    const src = new PassThrough();
    o.attach(src);
    src.write(Buffer.alloc(1 << 20, 97));
    expect(src.isPaused()).toBe(true);
    const ended = new Promise((resolve) => src.on("end", resolve));
    src.end();
    await ended;
    const r = track(await o.finish());
    // Only the spill is asserted here: a source that has ended is destroyed by
    // autoDestroy, and Node >= 26.1 makes resume() a no-op on a destroyed
    // stream, leaving its paused bit set. Drain release is covered below.
    expect(statSync(r.fullOutputPath!).size).toBe(1 << 20);
  });

  it("releases the source pause once the spill write drains", async () => {
    const o = new BoundedOutput({ maxBytes: 10, maxLines: 100, tailBytes: 64 });
    // Stay open: resume() only clears the paused bit on a live stream, and a
    // real child pipe outlives the backpressure episode it caused.
    const src = new PassThrough({ autoDestroy: false });
    o.attach(src);
    src.write(Buffer.alloc(1 << 20, 97));
    expect(src.isPaused()).toBe(true);
    expect(await settles(() => !src.isPaused())).toBe(true);
    const r = track(await o.finish());
    expect(statSync(r.fullOutputPath!).size).toBe(1 << 20);
    src.destroy();
  });
});
