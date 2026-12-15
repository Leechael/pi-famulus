import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { spawnSync } from 'node:child_process';

const workflow = name => readFileSync(new URL(`../.github/workflows/${name}.yml`, import.meta.url), 'utf8').replaceAll('\r\n', '\n');
const job = (text, name) => text.match(new RegExp(`^  ${name}:\\n([\\s\\S]*?)(?=^  [\\w-]+:|(?![\\s\\S]))`, 'm'))?.[1] ?? '';

test('PR CI runs Linux-only, reuses built manager binary for e2e, and enables flaky retry visibility', () => {
  const ci = workflow('ci');
  assert.doesNotMatch(ci, /macos-|windows-/, 'PR CI must stay on Linux runners');
  assert.doesNotMatch(ci, /resource_bench|native-packages/, 'PR CI must not run benchmarks or packaging');
  const build = job(ci, 'build-manager');
  assert.match(build, /cargo build --locked --release/);
  assert.match(build, /name: manager-linux-x64/);
  const e2e = job(ci, 'e2e');
  assert.match(e2e, /needs: \[pi-matrix, build-manager\]/);
  assert.doesNotMatch(e2e, /cargo build/, 'e2e must reuse the build-manager artifact instead of recompiling Rust');
  assert.match(e2e, /name: manager-linux-x64/);
  const manager = job(ci, 'manager-tests');
  assert.match(manager, /PI_FAMULUS_TEST_RETRIES: '1'/);
  assert.match(manager, /node \.\.\/scripts\/cargo-test-parallel\.mjs --locked --features test-clock/);
  assert.match(manager, /cargo build --locked && cargo test --locked --lib/);
  assert.match(manager, /PI_FAMULUS_RELAY_CONFORMANCE: 1/);
  assert.match(manager, /CARGO_PROFILE_DEV_DEBUG: line-tables-only/);
});

test('native-packages.yml focuses on packaging without manager-tests, resource_bench, or serial macOS bottleneck', () => {
  const native = workflow('native-packages');
  assert.doesNotMatch(native, /^  manager-tests:/m, 'manager-tests moved to ci.yml and nightly.yml');
  assert.doesNotMatch(native, /resource_bench/, 'resource_bench moved to nightly.yml');
  assert.doesNotMatch(native, /macos-hosted-/, 'only two macos-15-intel jobs run and may execute in parallel');
  const packs = job(native, 'native');
  assert.deepEqual([...packs.matchAll(/needs: (.+)/g)].map(m => m[1]), ['platforms']);
  assert.match(packs, /cargo build --locked --release --target "\$TARGET"/);
  assert.match(packs, /if: \$\{\{ !matrix\.cross \}\}/, 'native smoke test skips foreign cross-compiled targets');
  const smoke = packs.slice(packs.indexOf('- name: Install tarballs'));
  assert.ok(smoke.indexOf('npm_config_cache=$(npm config get cache)') >= 0);
  assert.ok(smoke.indexOf('export npm_config_cache\n') < smoke.indexOf('export HOME='), 'npm cache path must be captured before HOME isolation');
});

test('portable typechecks are not repeated but every installed pi version is checked', () => {
  const ci = workflow('ci');
  const compat = job(ci, 'extension-compat');
  const checks = compat.split(/(?=^      - )/m).filter(step => step.startsWith('      - run: npx tsc --noEmit'));
  assert.equal(checks.length, 2, 'locked source and installed compatibility phases');
  assert.match(checks[0], /if: matrix.pi-version == '1.0.0'/);
  assert.doesNotMatch(checks[1], /\n        if:/, 'every selected pi version must be typechecked');
  assert.match(job(ci, 'e2e'), /- run: npm run typecheck\n        working-directory: eval/);
  assert.match(job(ci, 'extension-node26'), /- run: npx tsc --noEmit/);
});

test('native smoke isolation still uses the npm cache restored by setup-node', t => {
  const packs = job(workflow('native-packages'), 'native');
  const smoke = packs.slice(packs.indexOf('- name: Install tarballs'));
  const preamble = smoke.match(/        run: \|\n([\s\S]*?)          unset PI_FAMULUS_MANAGER_PATH/)[1];
  const directory = mkdtempSync(join(tmpdir(), 'famulus-ci-cache-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const result = spawnSync('bash', ['-eo', 'pipefail', '-c', `before=$(npm config get cache)\n${preamble}\ntest "$(npm config get cache)" = "$before"`], {
    env: { ...process.env, RUNNER_TEMP: directory }, encoding: 'utf8',
  });
  assert.ifError(result.error);
  assert.equal(result.status, 0, result.stderr);
});

test('prek.toml defines local pre-commit and pre-push guardrails', () => {
  const prekUrl = new URL('../prek.toml', import.meta.url);
  assert.ok(existsSync(prekUrl), 'prek.toml must exist');
  const prek = readFileSync(prekUrl, 'utf8');
  assert.match(prek, /stages = \["pre-commit"\]/);
  assert.match(prek, /stages = \["pre-push"\]/);
  assert.match(prek, /scripts\/local-manager-tests\.sh/);
  assert.match(prek, /scripts\/local-e2e\.sh/);
});
