import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync, chmodSync, statSync, cpSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { execFileSync } from 'node:child_process';
import { PLATFORMS, validateMetadata, validateTag, validateGitTag } from './validate-release.mjs';
import { assertBinaryArch, npmSync, packedEntry, prepareNative } from './prepare-native.mjs';
import { publishPackages } from './publish-packages.mjs';
import { bumpRelease } from './bump-release.mjs';
import { compareSemver, writebackDecision, writebackRelease } from './writeback-release.mjs';

const repository = 'Leechael/pi-famulus';
const version = '0.1.0';
// Git's Windows checkout may use CRLF. Workflow syntax assertions should
// inspect the same logical text on every host, not the checkout line endings.
const workflow = name => readFileSync(new URL(`../.github/workflows/${name}.yml`, import.meta.url), 'utf8').replaceAll('\r\n', '\n');
function fixture(t, fixtureVersion = version) {
  const root = mkdtempSync(join(tmpdir(), 'famulus-release-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const put = (path, value) => { mkdirSync(join(root, path, '..'), { recursive: true }); writeFileSync(join(root, path), typeof value === 'string' ? value : JSON.stringify(value)); };
  const repo = directory => ({ type: 'git', url: `https://github.com/${repository}`, directory });
  put('extension/package.json', { name: 'pi-famulus', version: fixtureVersion, type: 'module', repository: repo('extension'), files: ['src', 'roam', 'bin', 'README.md'], bin: { 'pi-famulus': './bin/pi-famulus.js' }, optionalDependencies: Object.fromEntries(PLATFORMS.map(p => [p.name, fixtureVersion])) });
  put('extension/roam/plugin.json', { name: 'famulus', version: fixtureVersion, title: 'Famulus', description: 'Test package', requires: ['pi.harness', 'pi.sessions'] });
  put('extension/src/config.ts', 'export const config = true;');
  put('extension/src/manager-client.ts', `const EXTENSION_VERSION = "${fixtureVersion}";\n`);
  put('extension/src/native-manager.js', 'export const native = true;');
  put('extension/bin/pi-famulus.js', '#!/usr/bin/env node\nconsole.log("pi-famulus");');
  put('extension/README.md', 'Test package');
  put('manager/Cargo.toml', `[package]\nname = "pi-famulus"\nversion = "${fixtureVersion}"\n`);
  for (const p of PLATFORMS) put(`${p.directory}/package.json`, { name: p.name, version: fixtureVersion, main: `./${p.binary}`, exports: { './package.json': './package.json', './bin/pi-famulus': `./${p.binary}` }, files: [p.binary], os: [p.os], cpu: [p.arch], repository: repo(p.directory) });
  return { root, put };
}
function packAll(t, fixtureVersion = version) {
  const f = fixture(t, fixtureVersion);
  for (const p of PLATFORMS) {
    // Artifact validation needs bytes, not runnable cross-platform binaries.
    // Stage directly instead of executing a shell script disguised as .exe.
    f.put(`${p.directory}/${p.binary}`, `native fixture ${p.id} ${fixtureVersion}\n`);
    chmodSync(join(f.root, p.directory, p.binary), 0o755);
    mkdirSync(join(f.root, 'dist'), { recursive: true });
    npmSync(['pack', '--json', '--pack-destination', join(f.root, 'dist')], { cwd: join(f.root, p.directory), stdio: 'pipe' });
  }
  npmSync(['pack', '--json', '--pack-destination', join(f.root, 'dist')], { cwd: join(f.root, 'extension'), stdio: 'pipe' });
  return f;
}
const response = (status, body) => ({ status, ok: status >= 200 && status < 300, json: async () => body });
// actionlint validates YAML. This guard follows each shell scalar's parent
// indentation rather than assuming a fixed column, scalar style, or final LF.
function workflowRunBodies(text) {
  const lines = text.split('\n');
  const bodies = [];
  for (let i = 0; i < lines.length; i++) {
    const run = lines[i].match(/^( *)(- +)?run: *(.*)$/);
    if (!run) continue;
    const keyIndent = run[1].length + (run[2]?.length ?? 0);
    bodies.push(run[3]);
    while (i + 1 < lines.length) {
      const next = lines[i + 1];
      if (next.trim() && next.match(/^ */)[0].length <= keyIndent) break;
      bodies.push(next);
      i++;
    }
  }
  return bodies.join('\n');
}

function assertPublishingAuthority(publish) {
  assert.match(publish, /^concurrency:\n  group: npm-release\n  queue: max\n  cancel-in-progress: false\n/m, 'workflow-level release queue must retain pending runs');
  const validate = publish.match(/^  validate:\n([\s\S]*?)(?=^  [\w-]+:|(?![\s\S]))/m)?.[1] ?? '';
  assert.match(validate, /^    if: github\.ref == 'refs\/heads\/main'$/m, 'validate job must require main');
}

test('bump-release writes every versioned manifest including prerelease', t => {
  const { root, put } = fixture(t);
  put('manager/Cargo.lock', '[[package]]\nname = "pi-famulus"\nversion = "0.1.0"\n');
  put('extension/package-lock.json', {
    name: 'pi-famulus',
    version: '0.1.0',
    lockfileVersion: 3,
    packages: {
      '': { name: 'pi-famulus', version: '0.1.0', optionalDependencies: Object.fromEntries(PLATFORMS.map(p => [p.name, '0.1.0'])) },
      ...Object.fromEntries(PLATFORMS.map(p => [`../npm/${p.id}`, { name: p.name, version: '0.1.0' }])),
    },
  });
  bumpRelease(root, '0.1.3-beta.0');
  assert.equal(JSON.parse(readFileSync(join(root, 'extension/package.json'))).version, '0.1.3-beta.0');
  assert.equal(JSON.parse(readFileSync(join(root, 'extension/roam/plugin.json'))).version, '0.1.3-beta.0');
  assert.equal(JSON.parse(readFileSync(join(root, 'extension/package.json'))).optionalDependencies['pi-famulus-linux-x64'], '0.1.3-beta.0');
  assert.equal(JSON.parse(readFileSync(join(root, 'npm/linux-x64/package.json'))).version, '0.1.3-beta.0');
  assert.match(readFileSync(join(root, 'manager/Cargo.toml'), 'utf8'), /version = "0\.1\.3-beta\.0"/);
  assert.match(readFileSync(join(root, 'manager/Cargo.lock'), 'utf8'), /name = "pi-famulus"\nversion = "0\.1\.3-beta\.0"/);
  assert.match(readFileSync(join(root, 'extension/src/manager-client.ts'), 'utf8'), /EXTENSION_VERSION = "0\.1\.3-beta\.0"/);
  const lock = JSON.parse(readFileSync(join(root, 'extension/package-lock.json')));
  assert.equal(lock.version, '0.1.3-beta.0');
  assert.equal(lock.packages[''].version, '0.1.3-beta.0');
  assert.deepEqual(lock.packages[''].optionalDependencies, Object.fromEntries(PLATFORMS.map(p => [p.name, '0.1.3-beta.0'])));
  for (const p of PLATFORMS) assert.equal(lock.packages[`../npm/${p.id}`].version, '0.1.3-beta.0');
  validateMetadata(root, { tag: 'v0.1.3-beta.0', repository });
});

// The GUI workspace's lockfile: the manager by path, between other entries
// whose versions are not the release's.
const guiCargoLock = v => `version = 4\n\n[[package]]\nname = "phf"\nversion = "0.11.3"\n\n[[package]]\nname = "pi-famulus"\nversion = "${v}"\ndependencies = [\n "tokio",\n]\n\n[[package]]\nname = "pi-famulus-gui"\nversion = "0.0.0"\ndependencies = [\n "pi-famulus",\n]\n`;

test('bump-release moves the manager version the GUI lockfile pins, and nothing else in it', t => {
  const { root, put } = lockedFixture(t, '0.1.2');
  bumpRelease(root, '0.1.3');
  assert.equal(readFileSync(join(root, 'gui/Cargo.lock'), 'utf8'), guiCargoLock('0.1.3'), 'only the pi-famulus entry moves');
  // A lockfile without the entry is a broken tree, not something to skip.
  put('gui/Cargo.lock', guiCargoLock('0.1.3').replace('name = "pi-famulus"\n', 'name = "pi-famulus-renamed"\n'));
  assert.throws(() => bumpRelease(root, '0.1.4'), /gui[\\/]Cargo\.lock pi-famulus version not updated/);
});

function lockedFixture(t, v) {
  const f = fixture(t, v);
  f.put('manager/Cargo.lock', `[[package]]\nname = "pi-famulus"\nversion = "${v}"\n`);
  f.put('gui/Cargo.lock', guiCargoLock(v));
  f.put('extension/package-lock.json', {
    name: 'pi-famulus',
    version: v,
    lockfileVersion: 3,
    packages: {
      '': { name: 'pi-famulus', version: v, optionalDependencies: Object.fromEntries(PLATFORMS.map(p => [p.name, v])) },
      ...Object.fromEntries(PLATFORMS.map(p => [`../npm/${p.id}`, { name: p.name, version: v }])),
    },
  });
  return f;
}
// Every file that carries the release version. If bump-release learns a new
// one, add it here; the writeback must leave none on the old value.
function versionCarriers(root) {
  const json = path => JSON.parse(readFileSync(join(root, path), 'utf8'));
  const text = path => readFileSync(join(root, path), 'utf8');
  const lock = json('extension/package-lock.json');
  const distinct = values => [...new Set(Object.values(values))].join();
  return {
    'extension/package.json': json('extension/package.json').version,
    'extension/roam/plugin.json': json('extension/roam/plugin.json').version,
    'extension optionalDependencies': distinct(json('extension/package.json').optionalDependencies),
    ...Object.fromEntries(PLATFORMS.map(p => [`${p.directory}/package.json`, json(`${p.directory}/package.json`).version])),
    'manager/Cargo.toml': text('manager/Cargo.toml').match(/^version = "([^"]+)"/m)[1],
    'manager/Cargo.lock': text('manager/Cargo.lock').match(/name = "pi-famulus"\r?\nversion = "([^"]+)"/)[1],
    'gui/Cargo.lock': text('gui/Cargo.lock').match(/name = "pi-famulus"\r?\nversion = "([^"]+)"/)[1],
    'extension/src/manager-client.ts': text('extension/src/manager-client.ts').match(/EXTENSION_VERSION = "([^"]+)"/)[1],
    'package-lock root': lock.version,
    'package-lock packages[""]': lock.packages[''].version,
    'package-lock optionalDependencies': distinct(lock.packages[''].optionalDependencies),
    ...Object.fromEntries(PLATFORMS.map(p => [`package-lock ../npm/${p.id}`, lock.packages[`../npm/${p.id}`].version])),
  };
}

test('writeback-release moves every versioned file from the old version to the release', t => {
  const { root } = lockedFixture(t, '0.1.2');
  assert.ok(Object.values(versionCarriers(root)).every(v => v === '0.1.2'), 'fixture must start fully on the old version');
  assert.equal(writebackRelease(root, '0.1.6').write, true);
  assert.deepEqual(Object.entries(versionCarriers(root)).filter(([, v]) => v !== '0.1.6'), [], 'files left on a stale version');
  validateMetadata(root, { tag: 'v0.1.6', repository });
});

test('writeback-release is idempotent and never moves main backwards or records prereleases', t => {
  const { root } = lockedFixture(t, '0.1.6');
  const snapshot = () => JSON.stringify(versionCarriers(root)) + readFileSync(join(root, 'extension/package.json'), 'utf8');
  const before = snapshot();
  for (const release of ['0.1.6', '0.1.5', '0.1.7-beta.0', '0.1.7-nightly.20261010']) {
    assert.equal(writebackRelease(root, release).write, false, release);
    assert.equal(snapshot(), before, `${release} must not touch the tree`);
  }
  assert.equal(writebackDecision('0.1.9', '0.2.0').write, true);
  assert.equal(writebackDecision('0.9.0', '0.10.0').write, true, 'numeric, not lexical, comparison');
  assert.equal(writebackDecision('1.0.0', '0.99.99').write, false);
  assert.throws(() => writebackRelease(root, '0.1.7; rm -rf /'), /release tag/);
});

test('writeback compares by SemVer precedence, so a prerelease on main is not overwritten by an older stable', () => {
  assert.equal(writebackDecision('0.2.0-beta.1', '0.1.9').write, false, 'older stable must not replace a newer prerelease');
  assert.equal(writebackDecision('0.2.0-beta.1', '0.2.0').write, true, 'stable outranks its own prerelease');
  assert.equal(writebackDecision('0.2.0-beta.1', '0.3.0').write, true);
  assert.equal(writebackDecision('0.2.0', '0.2.0').write, false);
  assert.equal(writebackDecision('0.2.0', '0.2.0-beta.1').write, false);
  const ascending = ['0.2.0-alpha', '0.2.0-alpha.1', '0.2.0-alpha.beta', '0.2.0-beta', '0.2.0-beta.2', '0.2.0-beta.10', '0.2.0-rc.1', '0.2.0'];
  for (let i = 0; i < ascending.length - 1; i++) {
    assert.equal(compareSemver(ascending[i], ascending[i + 1]), -1, `${ascending[i]} < ${ascending[i + 1]}`);
    assert.equal(compareSemver(ascending[i + 1], ascending[i]), 1);
  }
  assert.equal(compareSemver('0.2.0-beta.2', '0.2.0-beta.10'), -1, 'numeric identifiers compare numerically');
  assert.equal(compareSemver('0.2.0-1', '0.2.0-a'), -1, 'numeric identifiers sort below alphanumeric');
  assert.equal(compareSemver('1.0.0+a', '1.0.0+b'), 0, 'build metadata is ignored');
  assert.throws(() => compareSemver('1.0', '1.0.0'), /not a SemVer/);
});

test('bump-release updates a CRLF Cargo.lock from a Windows checkout', t => {
  const { root, put } = fixture(t);
  put('manager/Cargo.lock', '[[package]]\r\nname = "pi-famulus"\r\nversion = "0.1.0"\r\n');
  put('extension/package-lock.json', {
    name: 'pi-famulus',
    version: '0.1.0',
    lockfileVersion: 3,
    packages: {
      '': { name: 'pi-famulus', version: '0.1.0', optionalDependencies: Object.fromEntries(PLATFORMS.map(p => [p.name, '0.1.0'])) },
      ...Object.fromEntries(PLATFORMS.map(p => [`../npm/${p.id}`, { name: p.name, version: '0.1.0' }])),
    },
  });
  bumpRelease(root, '0.1.5');
  const lock = readFileSync(join(root, 'manager/Cargo.lock'), 'utf8');
  assert.match(lock, /name = "pi-famulus"\r\nversion = "0\.1\.5"/);
  assert.match(lock, /\r\n/);
});

test('publication guards cannot be satisfied by comments or other jobs', () => {
  const publish = workflow('publish');
  assertPublishingAuthority(publish);
  assert.throws(() => assertPublishingAuthority(publish.replace('  queue: max', '  # queue: max')), /release queue/);
  assert.throws(() => assertPublishingAuthority(publish.replace("    if: github.ref == 'refs/heads/main'", "    # if: github.ref == 'refs/heads/main'")), /validate job/);
  const movedGuard = publish.replace("    if: github.ref == 'refs/heads/main'\n", '').replace('  publish:\n', "  publish:\n    if: github.ref == 'refs/heads/main'\n");
  assert.throws(() => assertPublishingAuthority(movedGuard), /validate job/);
});

function assertExtensionSourceInstall(ci) {
  const job = ci.match(/^  extension-compat:\n([\s\S]*?)(?=^  [\w-]+:|(?![\s\S]))/m)?.[1] ?? '';
  assert.ok(job.includes('      - run: npm ci\n      - run: npx tsc --noEmit\n'), 'extension source job (extension-compat) must install full dependencies before typecheck');
  assert.match(ci, /^  extension:\n    needs: \[pi-matrix, scripts, clippy, manager-tests, cli-text, extension-compat, extension-node26, build-manager, e2e\]$/m, 'historical extension check must aggregate scope and all Linux PR CI families');
  assert.match(ci, /assert.equal\(scope.result, 'success'/);
  // Each family is required exactly when the scope selected it (see ci-scope.test.mjs).
  assert.match(ci, /const expected = run \? 'success' : 'skipped';/);
  assert.match(ci, /assert.equal\(results\[name\]\?\.result, expected/);
}

test('extension source install guard cannot be satisfied by other jobs', () => {
  const ci = workflow('ci');
  assertExtensionSourceInstall(ci);
  const missingSourceInstall = ci.replace('      - run: npm ci\n      - run: npx tsc --noEmit\n', '      - run: npx tsc --noEmit\n');
  assert.ok(missingSourceInstall.includes('- run: npm ci\n'), 'other jobs still install dependencies');
  assert.throws(() => assertExtensionSourceInstall(missingSourceInstall), /extension source job/);
});

test('shell-expression guard covers blank lines, indentation and scalar styles', () => {
  for (const scalar of ['|', '|-', '>', '>+']) {
    for (const indent of [8, 10, 12]) {
      const workflow = `jobs:\n  publish:\n    steps:\n${' '.repeat(indent - 4)}- run: ${scalar}\n${' '.repeat(indent)}echo safe\n\n${' '.repeat(indent)}echo \${{ inputs.tag }}`;
      assert.match(workflowRunBodies(workflow), /\$\{\{/, `guard must cover ${scalar} at ${indent} spaces after a blank line`);
    }
  }
  assert.match(workflowRunBodies('      - run: echo "${{ inputs.tag }}"'), /\$\{\{/);
  assert.ok(!/\$\{\{/.test(workflowRunBodies('      - run: echo safe\n        env:\n          TAG: ${{ inputs.tag }}')));
});

test('explicit empty release tags are rejected by metadata and the actual CLI', t => {
  const { root } = fixture(t);
  assert.throws(() => validateMetadata(root, { tag: '' }), /release tag must/);
  assert.throws(() => execFileSync(process.execPath, [fileURLToPath(new URL('./validate-release.mjs', import.meta.url)), '--tag', ''], { cwd: root, stdio: 'pipe' }), /release tag must/);
});

// Publish computes a new tag, publishes npm, then creates the GitHub tag.
// Pre-publish --tag must therefore validate package metadata only.
test('CLI --tag validates metadata without requiring the git tag to exist yet', t => {
  const { root } = fixture(t);
  const cli = fileURLToPath(new URL('./validate-release.mjs', import.meta.url));
  const env = { ...process.env, GITHUB_REPOSITORY: repository };
  const output = execFileSync(process.execPath, [cli, '--tag', 'v0.1.0'], { cwd: root, encoding: 'utf8', env, stdio: 'pipe' });
  assert.match(output, /Validated all \d+ packages for v0\.1\.0/);
  assert.throws(
    () => execFileSync(process.execPath, [cli, '--tag', 'v0.1.0', '--require-git-tag'], { cwd: root, encoding: 'utf8', env, stdio: 'pipe' }),
    /not a git repository|Needed a single revision|refs\/tags\/v0\.1\.0/,
  );
  assert.throws(
    () => execFileSync(process.execPath, [cli, '--tag', 'v0.1.0', 'v0.1.0'], { cwd: root, encoding: 'utf8', env, stdio: 'pipe' }),
    /usage: validate-release\.mjs/,
  );
});

test('native files whitelist cannot ship an entire bin directory', t => {
  const { root, put } = fixture(t);
  const path = 'npm/linux-x64/package.json';
  const pkg = JSON.parse(readFileSync(join(root, path)));
  put(path, { ...pkg, files: ['bin'] });
  assert.throws(() => validateMetadata(root), /native files/);
});

test('actual checkout and CLI accept the renamed GitHub repository and reject the old identity', () => {
  const root = fileURLToPath(new URL('../', import.meta.url));
  const cli = fileURLToPath(new URL('./validate-release.mjs', import.meta.url));
  assert.equal(validateMetadata(root, { repository: 'Leechael/pi-famulus' }).length, PLATFORMS.length + 1);
  const output = execFileSync(process.execPath, [cli], {
    cwd: root, encoding: 'utf8', env: { ...process.env, GITHUB_REPOSITORY: 'Leechael/pi-famulus' }, stdio: 'pipe',
  });
  assert.match(output, /Validated all \d+ packages/);
  assert.throws(() => validateMetadata(root, { repository: 'Leechael/pi-better-subagents' }), /canonical GitHub repository/);
  assert.throws(() => execFileSync(process.execPath, [cli], {
    cwd: root, encoding: 'utf8', env: { ...process.env, GITHUB_REPOSITORY: 'Leechael/pi-better-subagents' }, stdio: 'pipe',
  }), /canonical GitHub repository/);
});

test('release checkout paths with spaces and percent signs run the actual CLI regression', t => {
  const { root } = fixture(t);
  const spaced = mkdtempSync(join(tmpdir(), 'famulus checkout % '));
  t.after(() => rmSync(spaced, { recursive: true, force: true }));
  cpSync(root, spaced, { recursive: true });
  cpSync(new URL('.', import.meta.url), join(spaced, 'scripts'), { recursive: true });
  const env = { ...process.env };
  delete env.NODE_TEST_CONTEXT;
  const output = execFileSync(process.execPath, ['--test', '--test-name-pattern=^actual checkout and CLI', join(spaced, 'scripts/release.test.mjs')], { env, encoding: 'utf8', stdio: 'pipe' });
  assert.match(output, /actual checkout and CLI accept the renamed GitHub repository/);
});

test('all packed packages include the approved MIT license', t => {
  const source = fileURLToPath(new URL('../', import.meta.url));
  const license = readFileSync(join(source, 'LICENSE'), 'utf8');
  assert.match(license, /^MIT License\r?\n/);
  const { root, put } = fixture(t);
  const destination = join(root, 'licensed-packs');
  mkdirSync(destination);
  for (const p of validateMetadata(source)) {
    const packageLicense = readFileSync(join(source, p.directory, 'LICENSE'), 'utf8');
    assert.equal(packageLicense, license, `same license: ${p.name}`);
    assert.equal(p.metadata.license, 'MIT');
    put(`${p.directory}/package.json`, p.metadata);
    put(`${p.directory}/LICENSE`, packageLicense);
    if (p.os) {
      put(`${p.directory}/${p.binary}`, '#!/bin/sh\necho license-pack-fixture\n');
      chmodSync(join(root, p.directory, p.binary), 0o755);
    }
    const pack = packedEntry(npmSync(['pack', '--json', '--pack-destination', destination], { cwd: join(root, p.directory), encoding: 'utf8', stdio: 'pipe' }));
    const packedLicense = execFileSync('tar', ['-xOzf', join(destination, pack.filename), 'package/LICENSE'], { encoding: 'utf8', stdio: 'pipe' });
    assert.equal(packedLicense, license, `license included despite files whitelist: ${p.name}`);
  }
});

test('Windows npm package uses win, not win32, to avoid registry spam filters', () => {
  for (const arch of ['x64', 'arm64']) {
    const windows = PLATFORMS.find(p => p.os === 'win32' && p.arch === arch);
    assert.equal(windows?.name, `pi-famulus-win-${arch}`);
    assert.equal(windows?.directory, `npm/win32-${arch}`);
    assert.deepEqual(windows && { os: windows.os, cpu: windows.arch }, { os: 'win32', cpu: arch });
  }
  const native = workflow('native-packages');
  assert.match(native, /native_tgz=\$\(node scripts\/prepare-native\.mjs "\$PLATFORM" "\$RUNNER_TEMP\/packages" \$cross_flag\)/);
  assert.match(native, /NATIVE_TGZ=\$native_tgz/);
  assert.match(
    native,
    /npm install --ignore-scripts --no-audit --no-fund \\\n\s+"@earendil-works\/pi-coding-agent@\$pi_version" \\\n\s+"\$RUNNER_TEMP\/packages\/pi-famulus-\$version\.tgz" \\\n\s+"\$NATIVE_TGZ"/,
    'smoke install must consume the prepare-native tarball path',
  );
  assert.match(native, /path: \$\{\{ env\.NATIVE_TGZ \}\}/, 'artifact upload must use the prepare-native path');
  assert.ok(!native.includes('pi-famulus-$PLATFORM-$version.tgz'), 'smoke install must not assume package name equals platform id');
  assert.ok(!native.includes('pi-famulus-${{ matrix.platform }}-*.tgz'), 'artifact upload must not glob by platform id');
});

test('release versions, literal repository and metadata contracts', t => {
  const { root, put } = fixture(t);
  assert.equal(validateMetadata(root, { tag: 'v0.1.0', repository }).length, PLATFORMS.length + 1);
  for (const bad of ['v01.1.0', '0.1.0', 'v1.2.3;echo pwn', 'v1.2.3\n', 'v1.2.3-beta', 'v1.2.3-nightly', 'v1.2.3-rc.1']) assert.throws(() => validateTag(bad));
  assert.equal(validateTag('v1.2.3-beta.0'), '1.2.3-beta.0');
  assert.equal(validateTag('v1.2.3-nightly.20261006'), '1.2.3-nightly.20261006');
  assert.equal(validateTag('v1.2.3-nightly.20261006.1'), '1.2.3-nightly.20261006.1');
  assert.throws(() => validateTag('v1.2.3-nightly.20250231'), /calendar day/);
  assert.throws(() => validateTag('v1.2.3-nightly.20251301'), /calendar day/);
  assert.throws(() => validateTag('v1.2.3-nightly.20251131'), /calendar day/);
  assert.throws(() => validateMetadata(root, { tag: 'v0.2.0', repository }), /version/);
  assert.throws(() => validateMetadata(root, { repository: 'other/repo' }), /repository/);
  const path = 'npm/linux-x64/package.json';
  const pkg = JSON.parse(readFileSync(join(root, path)));
  put(path, { ...pkg, scripts: { postinstall: 'bad' } });
  assert.throws(() => validateMetadata(root), /hook/);
  put(path, { ...pkg, main: './wrong' });
  assert.throws(() => validateMetadata(root), /main/);
  put(path, { ...pkg, version: '0.2.0' });
  assert.throws(() => validateMetadata(root), /version/);
  put(path, { ...pkg, exports: {} });
  assert.throws(() => validateMetadata(root), /exports/);
  put(path, { ...pkg, cpu: ['arm64'] });
  assert.throws(() => validateMetadata(root), /cpu/);
  put(path, { ...pkg, dependencies: { unexpected: '*' } });
  assert.throws(() => validateMetadata(root), /dependencies/);
  put(path, pkg);
  put('manager/Cargo.toml', '[package]\nversion = "0.2.0"\n');
  assert.throws(() => validateMetadata(root), /Cargo version/);
});

test('tag must be the checked-out commit and an ancestor of main (real git)', t => {
  const { root, put } = fixture(t);
  const git = (...args) => execFileSync('git', args, { cwd: root, stdio: 'pipe' });
  const cli = fileURLToPath(new URL('./validate-release.mjs', import.meta.url));
  const env = { ...process.env, GITHUB_REPOSITORY: repository };
  git('init', '-b', 'main'); git('config', 'user.email', 'test@example.com'); git('config', 'user.name', 'Test');
  git('add', '.'); git('commit', '-m', 'fixture'); git('tag', 'v0.1.0');
  git('update-ref', 'refs/remotes/origin/main', 'HEAD');
  validateGitTag(root, 'v0.1.0');
  assert.match(
    execFileSync(process.execPath, [cli, '--tag', 'v0.1.0', '--require-git-tag'], { cwd: root, encoding: 'utf8', env, stdio: 'pipe' }),
    /Validated all \d+ packages for v0\.1\.0/,
  );
  put('unrelated', 'next'); git('add', '.'); git('commit', '-m', 'next');
  assert.throws(() => validateGitTag(root, 'v0.1.0'), /checked-out/);
  git('tag', 'v0.2.0');
  assert.throws(() => validateGitTag(root, 'v0.2.0'), /ancestor/);
  git('update-ref', '-d', 'refs/remotes/origin/main');
  assert.throws(() => validateGitTag(root, 'v0.2.0'), /origin\/main.*missing|fetch.*origin\/main/);
});

// What `npm pack --json` printed for one fixture package: npm 8.19.4, 9.8.1,
// 10.2.3 and 11.19.0 as an array of entries, npm 12.2.0 as an object that maps
// the package name to the same entry.
test('the packed entry is read from the array npm up to 11 prints and the object npm 12 prints', () => {
  const entry = {
    id: 'pi-famulus-linux-x64@0.1.0', name: 'pi-famulus-linux-x64', version: '0.1.0', size: 208, unpackedSize: 94,
    shasum: '7ddc4359d77f2eb041c08048730fec6d17ccb5cf',
    integrity: 'sha512-8vMhOkBKIJXAmJbv43FbBiRW11Mr1ocMqqk16Vah/4ALdiIO0pBsVlAOcHLpPDz+P9FplJ/MLo9Dp0WneXMMHQ==',
    filename: 'pi-famulus-linux-x64-0.1.0.tgz',
    files: [{ path: 'bin/pi-famulus', size: 18, mode: 493 }, { path: 'package.json', size: 76, mode: 420 }],
    entryCount: 2, bundled: [],
  };
  const printed = value => `${JSON.stringify(value, null, 2)}\n`;
  assert.deepEqual(packedEntry(printed([entry])), entry, 'npm up to 11');
  assert.deepEqual(packedEntry(printed({ [entry.name]: entry })), entry, 'npm 12');
  // Anything else is refused, and the error shows what npm printed.
  const other = { ...entry, name: 'pi-famulus', filename: 'pi-famulus-0.1.0.tgz' };
  for (const output of [
    '', '\n', 'npm warn unexpected text\n', 'null', '5', '"pi-famulus-linux-x64-0.1.0.tgz"', '[]', '{}', '[null]',
    printed([entry, other]), printed({ [entry.name]: entry, [other.name]: other }),
    printed(entry), printed([{ ...entry, filename: undefined }]), printed({ [entry.name]: { ...entry, files: undefined } }),
  ]) {
    assert.throws(() => packedEntry(output), error => {
      assert.ok(error.message.includes(`got: ${JSON.stringify(output.slice(0, 300))}`), `${JSON.stringify(output.slice(0, 40))} gave: ${error.message}`);
      return true;
    });
  }
});

// These two tests exercise Unix executable bits/inodes with real sh fixtures.
// Windows prepareNative is exercised with the real PE binary in native CI.
test('prepare fails for missing/nonexecutable/wrong-version binary; real npm tarball contains binary', { skip: process.platform === 'win32' }, t => {
  const { root, put } = fixture(t);
  const p = PLATFORMS[0];
  const path = `manager/target/${p.target}/release/pi-famulus`;
  assert.throws(() => prepareNative(root, p.id, join(root, 'dist')), /binary/);
  put(path, '#!/bin/sh\necho pi-famulus 0.2.0\n');
  assert.throws(() => prepareNative(root, p.id, join(root, 'dist')), /executable/);
  chmodSync(join(root, path), 0o755);
  assert.throws(() => prepareNative(root, p.id, join(root, 'dist')), /version/);
  put(path, '#!/bin/sh\necho pi-famulus 0.1.0+fixture\n');
  const artifact = prepareNative(root, p.id, join(root, 'dist'));
  assert.match(execFileSync('tar', ['-tzf', artifact], { encoding: 'utf8' }), /package\/bin\/pi-famulus/);
});

test('re-preparing a native package atomically replaces its executable inode', { skip: process.platform === 'win32' }, t => {
  const { root, put } = fixture(t);
  const p = PLATFORMS[0];
  const source = `manager/target/${p.target}/release/pi-famulus`;
  put(source, '#!/bin/sh\necho pi-famulus 0.1.0+first\n');
  chmodSync(join(root, source), 0o755);
  prepareNative(root, p.id, join(root, 'dist'));
  const installed = join(root, p.directory, 'bin/pi-famulus');
  const previous = statSync(installed).ino;
  put(source, '#!/bin/sh\necho pi-famulus 0.1.0+second\n');
  prepareNative(root, p.id, join(root, 'dist'));
  assert.notEqual(statSync(installed).ino, previous, 'new inode avoids macOS code-signing breakage');
  assert.match(readFileSync(installed, 'utf8'), /\+second/);
});

function machOHeader(cpuType) {
  const buf = Buffer.alloc(64);
  buf.writeUInt32LE(0xfeedfacf, 0);
  buf.writeUInt32LE(cpuType, 4);
  return buf;
}

test('assertBinaryArch verifies Mach-O headers without requiring executable permissions', t => {
  const { root } = fixture(t);
  const darwinArm64 = PLATFORMS.find(p => p.id === 'darwin-arm64');
  const binary = join(root, 'pi-famulus');
  writeFileSync(binary, 'not-a-macho-binary');
  assert.throws(() => assertBinaryArch(binary, darwinArm64), /Mach-O/);
  writeFileSync(binary, machOHeader(0x01000007));
  assert.throws(() => assertBinaryArch(binary, darwinArm64), /CPU mismatch/);
  writeFileSync(binary, machOHeader(0x0100000c));
  assertBinaryArch(binary, darwinArm64);
});

// Windows cannot set the Unix execute bits required to package a Darwin binary.
test('prepareNative with cross=true verifies Mach-O target architecture without executing foreign binary', { skip: process.platform === 'win32' }, t => {
  const { root } = fixture(t);
  const darwinArm64 = PLATFORMS.find(p => p.id === 'darwin-arm64');
  const dir = join(root, 'manager/target', darwinArm64.target, 'release');
  mkdirSync(dir, { recursive: true });
  const binary = join(dir, 'pi-famulus');
  writeFileSync(binary, machOHeader(0x01000007), { mode: 0o755 });
  assert.throws(() => prepareNative(root, darwinArm64.id, join(root, 'dist'), { cross: true }), /CPU mismatch/);

  writeFileSync(binary, machOHeader(0x0100000c));
  const artifact = prepareNative(root, darwinArm64.id, join(root, 'dist'), { cross: true });
  assert.match(artifact, /pi-famulus-darwin-arm64-0\.1\.0\.tgz$/);
});

test('dry run uses all real packed candidates, natives first/root last, and never contacts registry', async t => {
  const { root } = packAll(t);
  const calls = [];
  await publishPackages(root, join(root, 'dist'), { tag: 'v0.1.0', repository, dryRun: true, fetchImpl: () => { throw Error('network forbidden'); }, run: (...args) => calls.push(args) });
  assert.equal(calls.length, PLATFORMS.length + 1);
  const lastArgs = calls.at(-1)[1];
  assert.match(lastArgs[lastArgs.indexOf('publish') + 1], /pi-famulus-0.1.0.tgz$/);
  for (const [, args, options] of calls) {
    assert.ok(args.includes('--dry-run'));
    assert.ok(args.includes('--provenance'));
    assert.ok(args.includes('--access'));
    assert.equal(args[args.indexOf('--tag') + 1], 'latest');
    assert.equal(options.shell, false);
  }
});

test('real release preflights all names before publish; bootstrap absence actionable', async t => {
  const { root } = packAll(t);
  const calls = [];
  const lookups = [];
  const missingName = PLATFORMS.at(-1).name;
  const fetchImpl = async url => {
    lookups.push(url);
    return response(url.endsWith(`/${missingName}`) || url.endsWith('/0.1.0') ? 404 : 200, {});
  };
  await assert.rejects(publishPackages(root, join(root, 'dist'), { tag: 'v0.1.0', dryRun: false, fetchImpl, run: (...args) => calls.push(args) }), /first publish.*trusted publisher \(publish\.yml, environment npm\)/i);
  assert.ok(lookups.includes(`https://registry.npmjs.org/${PLATFORMS[0].name}`), 'earlier package name exists');
  assert.ok(lookups.includes(`https://registry.npmjs.org/${missingName}`), 'a later package name is missing');
  assert.equal(calls.length, 0, 'no earlier package is published before the full preflight');
});

test('partial retry skips only byte-identical integrity; mismatch/network errors never publish', async t => {
  const { root } = packAll(t);
  const calls = [];
  const { createHash } = await import('node:crypto');
  const integrity = createHash('sha512').update(readFileSync(join(root, 'dist', 'pi-famulus-linux-x64-0.1.0.tgz'))).digest('base64');
  const fetchImpl = async url => url.endsWith('/0.1.0') ? (url.includes('linux-x64') ? response(200, { dist: { integrity: `sha512-${integrity}` } }) : response(404, {})) : response(200, {});
  await publishPackages(root, join(root, 'dist'), { tag: 'v0.1.0', dryRun: false, fetchImpl, run: (...args) => calls.push(args) });
  assert.equal(calls.length, PLATFORMS.length);
  const lastArgs = calls.at(-1)[1];
  assert.match(lastArgs[lastArgs.indexOf('publish') + 1], /pi-famulus-0.1.0.tgz$/);
  await assert.rejects(publishPackages(root, join(root, 'dist'), { tag: 'v0.1.0', dryRun: false, fetchImpl: async () => response(200, { dist: { integrity: 'sha512-other' } }), run: () => assert.fail('publish') }), /integrity/);
  await assert.rejects(publishPackages(root, join(root, 'dist'), { tag: 'v0.1.0', dryRun: false, fetchImpl: async () => response(503, {}), run: () => assert.fail('publish') }), /503/);
});

test('missing artifacts fail before any publication', async t => {
  const { root } = packAll(t);
  const opts = { tag: 'v0.1.0', dryRun: true, run: () => assert.fail('publish') };
  rmSync(join(root, 'dist', 'pi-famulus-darwin-x64-0.1.0.tgz'));
  await assert.rejects(publishPackages(root, join(root, 'dist'), opts), /artifact/);
});

test('tampered metadata and omitted native binary in real tarballs fail closed', async t => {
  const { root, put } = packAll(t);
  const directory = 'npm/linux-x64';
  const pkg = JSON.parse(readFileSync(join(root, directory, 'package.json')));
  const repack = () => npmSync(['pack', '--json', '--pack-destination', join(root, 'dist')], { cwd: join(root, directory), stdio: 'pipe' });
  const opts = { tag: 'v0.1.0', dryRun: true, run: () => assert.fail('publish') };
  put(`${directory}/package.json`, { ...pkg, main: './tampered' });
  repack();
  put(`${directory}/package.json`, pkg);
  await assert.rejects(publishPackages(root, join(root, 'dist'), opts), /artifact metadata/);
  rmSync(join(root, directory, 'bin/pi-famulus'));
  repack();
  await assert.rejects(publishPackages(root, join(root, 'dist'), opts), /package\/bin\/pi-famulus/);
});

test('real npm publish dry-run validates all packed artifacts without publication', async t => {
  // npm rejects dry-run republication of versions that already exist on the
  // registry, so the real-registry smoke test must pack a version below the
  // first real release that can never be published.
  const { root } = packAll(t, '0.0.1');
  await publishPackages(root, join(root, 'dist'), { tag: 'v0.0.1', dryRun: true, fetchImpl: () => assert.fail('registry lookup'), run: (command, args, options) => {
    assert.ok(args.includes('--dry-run'));
    // 0.0.1 is below the latest published version, so an explicit throwaway
    // dist-tag avoids npm's implicit-latest restriction; production releases
    // never use this version or tag.
    execFileSync(command, [...args, '--tag', 'famulus-smoke'], { ...options, stdio: 'pipe' });
  } });
});

test('e2e redirects temp only on Windows so failure artifact paths match', () => {
  const nightly = workflow('nightly');
  const steps = nightly.split(/(?=^      - )/m).filter(step => /^      - run: npm run test:e2e$/m.test(step));
  assert.equal(steps.length, 2, 'separate Windows and Unix e2e steps');
  const unix = steps.find(step => step.includes("if: runner.os != 'Windows'"));
  const windows = steps.find(step => step.includes("if: runner.os == 'Windows'"));
  assert.ok(unix && windows);
  assert.doesNotMatch(unix, /TEMP:|TMP:/, 'Unix must retain its ordinary temp directory');
  assert.match(windows, /TEMP: \$\{\{ runner.temp \}\}/);
  assert.match(windows, /TMP: \$\{\{ runner.temp \}\}/);
});

test('Windows dependency guard rejects VC and Universal CRT imports', () => {
  const native = workflow('native-packages');
  const pattern = native.match(/if \(\$imports -match '([^']+)'\)/)?.[1];
  assert.ok(pattern, 'release workflow must inspect DLL dependencies');
  const forbidden = new RegExp(pattern.replace('(?i)', ''), 'i');
  for (const dll of ['VCRUNTIME140.dll', 'vcruntime140_1.dll', 'MSVCP140.dll', 'MSVCR120.dll', 'CONCRT140.dll', 'ucrtbase.dll', 'api-ms-win-crt-runtime-l1-1-0.dll', 'api-ms-win-crt-stdio-l1-1-0.dll']) {
    assert.match(`    ${dll}`, forbidden, dll);
  }
  for (const dll of ['KERNEL32.dll', 'ntdll.dll', 'WS2_32.dll', 'api-ms-win-core-synch-l1-2-0.dll']) {
    assert.doesNotMatch(`    ${dll}`, forbidden, dll);
  }
});

test('workflow literal security, release graph and host/target contracts', () => {
  const native = workflow('native-packages');
  // Matrix rows come from one list; it must name exactly the released targets.
  const rows = JSON.parse(readFileSync(new URL('../.github/native-platforms.json', import.meta.url), 'utf8'));
  assert.deepEqual(rows.map(r => [r.platform, r.target]), PLATFORMS.map(p => [p.id, p.target]));
  assert.deepEqual(rows.map(r => r.runner), ['ubuntu-24.04', 'ubuntu-24.04-arm', 'macos-15-intel', 'macos-15-intel', 'windows-latest', 'windows-11-arm']);
  const nativeBlock = native.match(/^  native:\n([\s\S]*?)(?=^  [\w-]+:|(?![\s\S]))/m)[1];
  assert.match(nativeBlock, /matrix: \$\{\{ fromJSON\(needs\.platforms\.outputs\.matrix\) \}\}/, 'native');
  assert.match(nativeBlock, /runs-on: \$\{\{ matrix\.runner \}\}/, 'native');
  const nightly = workflow('nightly');
  // One complete suite per platform on the simulated clock, plus the cheap
  // default-feature library lane and the seven in-process relay cases.
  assert.ok(nightly.includes('cargo test --locked --features test-clock\n'));
  assert.ok(nightly.includes('cargo test --locked --lib\n'));
  assert.ok(nightly.includes('cargo test --locked --features test-clock --test relay_conformance rust_relay_ -- --ignored --test-threads=1\n'));
  assert.ok(!/cargo test --locked\n/.test(nightly), 'the full suite must not rerun on the real clock');
  assert.equal(
    (native.match(/shell: bash\n        run: node scripts\/bump-release\.mjs "\$RELEASE_VERSION"/g) ?? []).length,
    2,
    'bump-release must use bash so Windows pwsh does not pass a literal $RELEASE_VERSION',
  );
  const windowsCrt = readFileSync(new URL('../manager/.cargo/config.toml', import.meta.url), 'utf8');
  assert.match(windowsCrt, /\[target\.x86_64-pc-windows-msvc\]\s*rustflags = \["-C", "target-feature=\+crt-static"\]/);
  assert.ok(native.includes('$imports = & $dumpbin /dependents "manager/target/$env:TARGET/release/pi-famulus.exe"'));
  assert.ok(native.includes("throw 'Release binary must statically link the VC runtime'"));
  assert.ok(native.includes('resolveManagerPath(DEFAULT_CONFIG'));
  assert.ok(native.includes("packages['node_modules/@earendil-works/pi-coding-agent'].version"));
  assert.ok(native.includes('"@earendil-works/pi-coding-agent@$pi_version"'));
  assert.ok(!native.includes('id-token:'));
  const ci = workflow('ci');
  assert.ok(!ci.includes('npm ci --omit=optional'), 'source installs must retain TypeScript/Rollup native optional bindings');
  assertExtensionSourceInstall(ci);
  assert.ok(ci.includes('npm run test:graders'));
  assert.ok(nightly.includes("${{ runner.os == 'Windows' && runner.temp || '/tmp' }}/eval-*/h/manager.log"));
  const publish = workflow('publish');
  assert.ok(publish.includes('needs: [validate, packages, tests]'));
  assert.ok(publish.includes('uses: ./.github/workflows/native-packages.yml'));
  assert.ok(publish.includes('cancel-in-progress: false'));
  assertPublishingAuthority(publish);
  assert.ok(!/^  release:/m.test(publish), 'tag-triggered workflows cannot use the main-only publishing environment');
  const channelInput = publish.match(/^      channel:\n([\s\S]*?)(?=^      dry_run:)/m)?.[1] ?? '';
  const dryRunInput = publish.match(/^      dry_run:\n([\s\S]*?)(?=^      run_tests:)/m)?.[1] ?? '';
  assert.match(channelInput, /^        default: patch$/m, 'channel must default to patch');
  assert.match(dryRunInput, /^        default: false$/m, 'dry_run must default off');
  assert.ok(!publish.includes('default: true'), 'dry_run and run_tests must not default on');
  assert.ok(publish.includes('type: choice'));
  for (const channel of ['beta', 'nightly', 'patch', 'minor', 'major']) {
    assert.match(publish, new RegExp(`^          - ${channel}$`, 'm'), channel);
  }
  assert.ok(publish.includes('scripts/next-release.mjs'));
  assert.ok(publish.includes('scripts/bump-release.mjs'));
  assert.match(
    publish,
    /node scripts\/bump-release\.mjs "\$RELEASE_VERSION"\n\s*node scripts\/validate-release\.mjs --tag "\$RELEASE_TAG"\n/,
    'pre-publish validation must use --tag without requiring the git tag that is created after npm publish',
  );
  assert.ok(!publish.includes('--require-git-tag'), 'pre-publish validation must not require a git tag that does not exist yet');
  assert.ok(publish.includes('node scripts/github-release.mjs'), 'GitHub tag/release creation must run the tested helper');
  assert.ok(
    publish.indexOf('node scripts/validate-release.mjs --tag "$RELEASE_TAG"') < publish.indexOf('node scripts/github-release.mjs'),
    'metadata revalidation must precede GitHub tag creation',
  );
  assert.ok(!publish.includes('api_get()'), 'inline GitHub tag lookup bash must not return; helper owns 422-as-missing');
  assert.ok(!publish.includes('Existing release tag'));
  assert.equal((publish.match(/id-token: write/g) ?? []).length, 1);
  assert.equal((publish.match(/^    environment: npm$/gm) ?? []).length, 1);
  assert.ok(!/NPM_TOKEN|NODE_AUTH_TOKEN|npm whoami|npm login/.test(publish));
  const runBodies = workflowRunBodies(publish);
  assert.ok(!/\$\{\{[^}]+\}\}/.test(runBodies));
});

test('release version is written back to main only after a real, successful publish', () => {
  const publish = workflow('publish');
  const record = publish.match(/^  record-version:\n([\s\S]*?)(?=^  [\w-]+:|(?![\s\S]))/m)?.[1] ?? '';
  assert.ok(record, 'record-version job must exist');
  assert.match(record, /^    needs: \[validate, publish\]$/m, 'must wait for the publish job (which creates the tag and release)');
  assert.match(record, /^    if: needs\.validate\.outputs\.dry_run == 'false'$/m, 'dry runs must not write to main');
  assert.match(record, /^          ref: main$/m, 'edit the latest main, not the tagged commit');
  assert.match(record, /node scripts\/writeback-release\.mjs "\$RELEASE_VERSION"/);
  assert.match(record, /^          set -euo pipefail$/m, 'GitHub default bash is `bash -e {0}`: without pipefail a failure is masked');
  assert.ok(!/writeback-release\.mjs[^\n]*\|/.test(record), 'do not pipe the script: the pipe would hide its exit code');
  assert.match(record, /origin HEAD:main/);
  assert.match(record, /chore\(release\): v\$RELEASE_VERSION/);
  assert.ok(!/id-token/.test(record) && !/environment:/.test(record), 'the write-back job needs neither npm OIDC nor the npm environment');
  assert.match(record, /^      contents: write$/m);
  assert.ok(!/NPM|npm publish/.test(record), 'no publish credentials in the write-back job');
});
