import assert from 'node:assert/strict';
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, openSync, readSync, closeSync, renameSync, rmSync, statSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { delimiter, dirname, join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { PLATFORMS, validateMetadata } from './validate-release.mjs';

/**
 * Invoke npm without a shell. On Windows, `.cmd` shims need `shell:true`, which
 * reopens argument-injection risk; prefer `node path/to/npm-cli.js` instead.
 */
function resolveNpm() {
  if (process.platform !== 'win32') {
    return { command: 'npm', prefix: [] };
  }
  const candidates = [];
  // npm 9's npx can export npx-cli.js here; it is not an npm launcher.
  if (process.env.npm_execpath && /(?:^|[\\/])npm-cli\.js$/i.test(process.env.npm_execpath)) {
    candidates.push(process.env.npm_execpath);
  }
  for (const dir of (process.env.PATH || '').split(delimiter)) {
    if (!dir) continue;
    candidates.push(join(dir, 'node_modules', 'npm', 'bin', 'npm-cli.js'));
    candidates.push(join(dirname(dir), 'node_modules', 'npm', 'bin', 'npm-cli.js'));
    candidates.push(join(dir, 'npm-cli.js'));
  }
  for (const cli of candidates) {
    if (cli && existsSync(cli)) {
      return { command: process.execPath, prefix: [cli] };
    }
  }
  throw new Error('cannot locate npm-cli.js; set npm_execpath or put npm on PATH');
}

export function npmSync(args, options = {}, run = execFileSync) {
  const { command, prefix } = resolveNpm();
  return run(command, [...prefix, ...args], {
    ...options,
    shell: false,
  });
}

function readHeader(binary, length = 256) {
  const buf = Buffer.alloc(length);
  const fd = openSync(binary, 'r');
  try {
    const bytesRead = readSync(fd, buf, 0, length, 0);
    return buf.subarray(0, bytesRead);
  } finally {
    closeSync(fd);
  }
}

/**
 * Verify that a compiled binary's executable header matches the target OS and CPU architecture.
 * Used when cross-compiling (e.g., darwin-arm64 on macos-15-intel) where executing the binary is impossible.
 */
export function assertBinaryArch(binary, platform) {
  const header = readHeader(binary, 256);
  if (platform.os === 'darwin') {
    assert.ok(header.length >= 8, `truncated Mach-O header: ${binary}`);
    assert.equal(header.readUInt32LE(0), 0xfeedfacf, `expected 64-bit Mach-O binary: ${binary}`);
    const expectedCpu = platform.arch === 'arm64' ? 0x0100000c : 0x01000007;
    assert.equal(header.readUInt32LE(4), expectedCpu, `Mach-O CPU mismatch for ${platform.id}: ${binary}`);
    return;
  }
  if (platform.os === 'linux') {
    assert.ok(header.length >= 20, `truncated ELF header: ${binary}`);
    assert.equal(header.subarray(0, 4).toString('binary'), '\x7fELF', `expected ELF binary: ${binary}`);
    assert.equal(header[4], 2, `expected 64-bit ELF binary: ${binary}`);
    const expectedMachine = platform.arch === 'arm64' ? 183 : 62;
    assert.equal(header.readUInt16LE(18), expectedMachine, `ELF machine mismatch for ${platform.id}: ${binary}`);
    return;
  }
  if (platform.os === 'win32') {
    assert.ok(header.length >= 64, `truncated PE/DOS header: ${binary}`);
    assert.equal(header.readUInt16LE(0), 0x5a4d, `expected PE/MZ binary: ${binary}`);
    const peOffset = header.readUInt32LE(60);
    const peBuf = peOffset + 6 <= header.length ? header : readHeader(binary, peOffset + 6);
    assert.ok(peBuf.length >= peOffset + 6, `truncated PE header at ${peOffset}: ${binary}`);
    assert.equal(peBuf.subarray(peOffset, peOffset + 4).toString('binary'), 'PE\0\0', `missing PE signature: ${binary}`);
    const expectedMachine = platform.arch === 'arm64' ? 0xaa64 : 0x8664;
    assert.equal(peBuf.readUInt16LE(peOffset + 4), expectedMachine, `PE machine mismatch for ${platform.id}: ${binary}`);
    return;
  }
  throw new Error(`unsupported OS for binary arch check: ${platform.os}`);
}

/**
 * The entry `npm pack --json` prints for the one package it packed. npm up to
 * 11 prints an array of entries, npm 12 an object that maps each package name
 * to its entry; the entries are the same. Anything else, such as no output or
 * no entry, is an error that shows what npm printed.
 */
export function packedEntry(stdout) {
  let parsed;
  try { parsed = JSON.parse(stdout); } catch { /* not JSON: reported below */ }
  const entries = Array.isArray(parsed) ? parsed : Object.values(parsed !== null && typeof parsed === 'object' ? parsed : {});
  const [entry] = entries;
  assert.ok(
    entries.length === 1 && entry !== null && typeof entry === 'object' && typeof entry.filename === 'string' && Array.isArray(entry.files),
    `npm pack --json must print one packed package with its filename and files, got: ${JSON.stringify(String(stdout).slice(0, 300))}`,
  );
  return entry;
}

export function prepareNative(root, platform, destination, { cross = false } = {}) {
  const p = PLATFORMS.find(p => p.id === platform);
  assert.ok(p, `unsupported platform: ${platform}`);
  const packages = validateMetadata(root);
  const version = packages[0].metadata.version;
  const exeName = p.os === 'win32' ? 'pi-famulus.exe' : 'pi-famulus';
  const binary = join(root, 'manager/target', p.target, 'release', exeName);
  let stat;
  try { stat = statSync(binary); } catch { throw new Error(`missing native binary: ${binary}`); }
  assert.ok(stat.isFile() && stat.size > 0 && (p.os === 'win32' || (stat.mode & 0o111)), `native binary must be a nonempty executable: ${binary}`);
  if (cross) {
    assertBinaryArch(binary, p);
  } else {
    const output = execFileSync(binary, ['--version'], { encoding: 'utf8', timeout: 10_000 }).trim();
    assert.match(output, new RegExp(`^pi-famulus ${version.replaceAll('.', '\\.')}([+][\\w.-]+)?$`), 'native binary version must match package version');
  }
  const binDir = join(root, p.directory, 'bin');
  mkdirSync(binDir, { recursive: true });
  // A new inode is essential on macOS: overwriting a previously executed
  // Mach-O file in place can invalidate its code-signing cache.
  // Resolvers ask for the `./bin/pi-famulus` export, which maps to p.binary.
  const stage = mkdtempSync(join(binDir, '.stage-'));
  try {
    const stagedBinary = join(stage, exeName);
    copyFileSync(binary, stagedBinary);
    if (p.os !== 'win32') chmodSync(stagedBinary, 0o755);
    renameSync(stagedBinary, join(root, p.directory, p.binary));
  } finally {
    rmSync(stage, { recursive: true, force: true });
  }
  destination = resolve(destination);
  mkdirSync(destination, { recursive: true });
  const pack = packedEntry(npmSync(['pack', '--json', '--pack-destination', destination], { cwd: join(root, p.directory), encoding: 'utf8' }));
  assert.equal(pack.name, p.name);
  assert.equal(pack.version, version);
  assert.ok(pack.files.some(f => f.path === p.binary && f.size > 0), 'packed artifact must contain native binary');
  return join(destination, pack.filename);
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  try {
    const args = process.argv.slice(2);
    const cross = args.includes('--cross');
    const positional = args.filter(a => a !== '--cross');
    assert.equal(positional.length, 2, 'usage: prepare-native.mjs <os-arch> <pack-destination> [--cross]');
    console.log(prepareNative(process.cwd(), positional[0], positional[1], { cross }));
  } catch (error) { console.error(error.message); process.exitCode = 1; }
}
