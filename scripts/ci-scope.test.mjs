import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, statSync } from 'node:fs';
import { matchesGlob } from 'node:path';
import { runInNewContext } from 'node:vm';
import { spawnSync } from 'node:child_process';

const read = path => readFileSync(new URL(`../${path}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');
const actionPath = '.github/actions/ci-scope/action.yml';

function expression(text, key) {
  const match = text.match(new RegExp(`^\\s*${key}: \\$\\{\\{ (.+?) \\}\\}\\s*$`, 'm'));
  assert.ok(match, `missing expression: ${key}`);
  return match[1];
}
const evaluate = (source, context) => runInNewContext(
  source.replace(/\.([A-Za-z_]\w*(?:-\w+)+)/g, "['$1']"), context, { timeout: 100 },
);

function filterPatterns(action, name) {
  const block = action.match(new RegExp(`^ {10}${name}:\\n((?: {12}- '[^']+'\\n)+)`, 'm'))?.[1];
  assert.ok(block, `missing filter: ${name}`);
  return [...block.matchAll(/'([^']+)'/g)].map(match => match[1]);
}

function job(workflow, name) {
  const match = workflow.match(new RegExp(`^  ${name}:\\n([\\s\\S]*?)(?=^  [\\w-]+:|$(?![\\s\\S]))`, 'm'));
  assert.ok(match, `missing job: ${name}`);
  return match[1];
}

test('only the reviewed documentation allowlist can skip code checks', () => {
  const action = read(actionPath);
  const patterns = filterPatterns(action, 'code');
  assert.deepEqual(patterns, [
    '!README.md',
    '!README_CN.md',
    '!docs/**',
    '!extension/README.md',
    '!npm/**/README.md',
    '!npm/CONTEXT.md',
    '!manager/TESTING.md',
    '!manager/MONITOR_OUTPUT.md',
    '!eval/*.md',
    '!eval/ablation/fixtures/README.md',
  ]);
  assert.match(action, /predicate-quantifier: every/);
  const code = files => files.some(file => patterns.every(pattern => !matchesGlob(file, pattern.slice(1))));
  const docs = [
    'README.md', 'README_CN.md', 'docs/guide.md', 'docs/nested/guide.md',
    'extension/README.md', 'npm/README.md', 'npm/linux-x64/README.md',
    'npm/nested/package/README.md', 'npm/CONTEXT.md', 'manager/TESTING.md',
    'manager/MONITOR_OUTPUT.md', 'eval/README.md', 'eval/NOTES.md',
    'eval/ablation/fixtures/README.md',
  ];
  for (const path of docs) assert.equal(code([path]), false, path);
  const executable = [
    'extension/prompts/default.md', 'extension/prompts/nested/README.md',
    'eval/scenarios/scenario.md', 'eval/scenarios/nested/README.md',
    'eval/ablation/README.md', 'eval/ablation/fixtures/prompt.md',
    'README_OTHER.md', 'CONTEXT.md', 'manager/README.md', 'npm/pkg/CONTEXT.md',
    'docs-other/guide.md', 'extension/src/index.ts', 'manager/src/main.rs',
    'eval/package-lock.json', 'npm/pkg/package.json', '.github/workflows/ci.yml',
    '.github/pi-compat.json', '.github/actions/ci-scope/action.yml', 'scripts/readme-sync.test.mjs',
  ];
  for (const path of executable) {
    assert.equal(code([path]), true, path);
    assert.equal(code([...docs, path]), true, `mixed docs/code: ${path}`);
  }
  assert.equal(code(docs), false);
  assert.equal(code([]), false);
});

test('force and non-diff events always require code checks; PRs use their full diff', () => {
  const action = read(actionPath);
  assert.match(action, /force:\n(?:[^\n]*\n)*?    default: 'false'/);
  assert.match(action, /using: composite/);
  assert.match(action, /uses: dorny\/paths-filter@[0-9a-f]{40} # v4/);
  const output = expression(action, 'value');
  const filterIf = expression(action, 'if');
  const base = expression(action, 'base');
  for (const event of ['push', 'pull_request', 'workflow_dispatch', 'schedule', 'workflow_call', 'release']) {
    for (const force of ['false', 'true']) {
      for (const changed of ['false', 'true']) {
        const filtered = force === 'false' && ['push', 'pull_request'].includes(event);
        const context = {
          inputs: { force },
          github: { event_name: event, event: { before: 'previous-push-sha' } },
          steps: { changes: { outputs: { code: filtered ? changed : undefined } } },
        };
        assert.equal(evaluate(filterIf, context), filtered, `${event}, force=${force}`);
        assert.equal(evaluate(output, context), filtered ? changed : 'true', `${event}, force=${force}, changes=${changed}`);
        assert.equal(evaluate(base, context), event === 'push' ? 'previous-push-sha' : '');
      }
    }
  }
});

test('surgical path scoping isolates docs, scripts, manager tests, manager src, extension, eval, and fails closed on ci_core/unmapped', () => {
  const action = read(actionPath);
  const code = filterPatterns(action, 'code');
  const unmapped = filterPatterns(action, 'unmapped');
  const areas = Object.fromEntries(
    ['rust', 'rust_src', 'extension', 'eval', 'ci_core'].map(name => [name, filterPatterns(action, name)]),
  );
  const every = (patterns, files) => files.some(file => patterns.every(pattern => !matchesGlob(file, pattern.slice(1))));
  const some = (patterns, files) => files.some(file => patterns.some(pattern => matchesGlob(file, pattern)));
  const classify = files => {
    const isCode = every(code, files);
    const isUnmapped = every(unmapped, files);
    const isCiCore = some(areas.ci_core, files);
    const pick = name => isCode && (some(areas[name], files) || isCiCore || isUnmapped);
    return {
      code: isCode,
      scripts: isCode,
      rust: pick('rust'),
      rust_src: pick('rust_src'),
      extension: pick('extension'),
      eval: pick('eval'),
    };
  };
  const none = { code: true, scripts: true, rust: false, rust_src: false, extension: false, eval: false };
  const all = { code: true, scripts: true, rust: true, rust_src: true, extension: true, eval: true };
  const cases = [
    [['README.md', 'docs/x.md', 'manager/TESTING.md'], { code: false, scripts: false, rust: false, rust_src: false, extension: false, eval: false }],
    [['scripts/release.test.mjs'], none],
    [['.github/workflows/publish.yml'], none],
    [['.github/workflows/nightly.yml'], none],
    [['.github/workflows/native-packages.yml'], none],
    [['.github/workflows/upstream-drift.yml'], none],
    [['prek.toml'], none],
    [['LICENSE'], none],
    [['.gitignore'], none],
    [['npm/linux-x64/package.json'], none],
    [['assets/logo.png'], none],
    [['scripts/cargo-test-parallel.mjs'], { ...none, rust: true }],
    [['manager/tests/intercom.rs'], { ...none, rust: true }],
    [['manager/src/main.rs'], { ...none, rust: true, rust_src: true }],
    [['manager/Cargo.toml', 'manager/Cargo.lock'], { ...none, rust: true, rust_src: true }],
    [['extension/src/index.ts'], { ...none, extension: true }],
    [['.github/pi-compat.json'], { ...none, extension: true }],
    [['scripts/install-pi-compat.sh'], { ...none, extension: true }],
    [['eval/e2e/faux.test.ts'], { ...none, eval: true }],
    [['.github/workflows/ci.yml'], all],
    [['.github/actions/ci-scope/action.yml'], all],
    [['unknown-new-dir/file.ts'], all],
  ];
  for (const [files, expected] of cases) assert.deepEqual(classify(files), expected, files.join(', '));
});

test('component outputs are explicit strings, forced for non-diff events and docs-only aware', () => {
  const action = read(actionPath);
  for (const area of ['rust', 'rust_src', 'extension', 'eval']) {
    const block = action.slice(action.indexOf(`  ${area}:\n    description:`));
    const output = expression(block, 'value');
    for (const event of ['push', 'pull_request', 'workflow_dispatch', 'schedule', 'workflow_call']) {
      for (const force of ['false', 'true']) {
        const filtered = force === 'false' && ['push', 'pull_request'].includes(event);
        for (const code of ['false', 'true']) {
          for (const own of ['false', 'true']) {
            for (const ciCore of ['false', 'true']) {
              for (const unmapped of ['false', 'true']) {
                const context = {
                  inputs: { force },
                  github: { event_name: event },
                  steps: filtered
                    ? { changes: { outputs: { code, unmapped } }, areas: { outputs: { [area]: own, ci_core: ciCore } } }
                    : { changes: { outputs: {} }, areas: { outputs: {} } },
                };
                const expected = !filtered || (code === 'true' && (own === 'true' || ciCore === 'true' || unmapped === 'true')) ? 'true' : 'false';
                assert.equal(evaluate(output, context), expected, `${area} ${event} force=${force} code=${code} own=${own} ciCore=${ciCore} unmapped=${unmapped}`);
              }
            }
          }
        }
      }
    }
  }
});

test('docs-only changes still validate README synchronization and links', () => {
  const action = read(actionPath);
  const docsStep = action.slice(action.indexOf('    - name: Check README'));
  assert.match(docsStep, /shell: bash/);
  assert.match(docsStep, /run: node --test scripts\/readme-sync\.test\.mjs/);
  for (const code of ['false', 'true', undefined]) {
    assert.equal(evaluate(expression(docsStep, 'if'), { steps: { changes: { outputs: { code } } } }), code === 'false');
  }
});

// One manager test reads text outside manager/: the docs, the extension,
// the evals and the scripts. `cli_text` selects it as a job of its own where
// that text changed and the manager tests, which include it, do not run.
// The decisions below come from the action's own filters and expressions.
test('text the CLI command scan reads runs the scan on its own, unless the manager tests run', () => {
  const action = read(actionPath);
  const negated = name => {
    const patterns = filterPatterns(action, name);
    return files => String(files.some(file => patterns.every(pattern => !matchesGlob(file, pattern.slice(1)))));
  };
  const listed = name => {
    const patterns = filterPatterns(action, name);
    return files => String(files.some(file => patterns.some(pattern => matchesGlob(file, pattern))));
  };
  const filters = { code: negated('code'), unmapped: negated('unmapped'), rust: listed('rust'), cli_text: listed('cli_text'), ci_core: listed('ci_core') };
  const value = name => expression(action.slice(action.indexOf(`  ${name}:\n    description:`)), 'value');
  const decide = (files, event = 'pull_request', force = 'false') => {
    const filtered = force === 'false' && ['push', 'pull_request'].includes(event);
    const result = name => (filtered ? filters[name](files) : undefined);
    const context = {
      inputs: { force },
      github: { event_name: event },
      steps: {
        changes: { outputs: { code: result('code'), unmapped: result('unmapped') } },
        areas: { outputs: { rust: result('rust'), cli_text: result('cli_text'), ci_core: result('ci_core') } },
      },
    };
    return { rust: evaluate(value('rust'), context), cli_text: evaluate(value('cli_text'), context) };
  };
  const alone = { rust: 'false', cli_text: 'true' };
  const inManagerTests = { rust: 'true', cli_text: 'false' };
  const neither = { rust: 'false', cli_text: 'false' };
  const both = { rust: 'true', cli_text: 'true' };
  const cases = [
    [['docs/cli.md'], alone],
    [['docs/nested/guide.md'], alone],
    [['README.md'], alone],
    [['README_CN.md'], alone],
    [['manager/TESTING.md'], alone],
    [['extension/src/index.ts'], alone],
    [['extension/prompts/default.md'], alone],
    [['eval/README.md'], alone],
    [['eval/e2e/faux.test.ts'], alone],
    [['scripts/release.test.mjs'], alone],
    [['scripts/install-pi-compat.sh'], alone],
    [['docs/cli.md', 'extension/src/index.ts', 'npm/CONTEXT.md'], alone],
    // The scan lists docs/plans and skips it; a filter that adds paths cannot.
    [['docs/plans/2026-12-05-hosted-mcp-plan.md'], alone],
    [['manager/src/cli.rs'], inManagerTests],
    [['manager/tests/cli.rs'], inManagerTests],
    [['manager/Cargo.lock'], inManagerTests],
    [['scripts/cargo-test-parallel.mjs'], inManagerTests],
    [['docs/cli.md', 'manager/tests/cli.rs'], inManagerTests],
    [['manager/TESTING.md', 'scripts/release.test.mjs'], inManagerTests],
    [['manager/MONITOR_OUTPUT.md'], neither],
    [['extension/README.md'], neither],
    [['extension/package.json'], neither],
    [['npm/CONTEXT.md'], neither],
    [['npm/linux-x64/package.json'], neither],
    [['.github/workflows/publish.yml'], neither],
    [['.github/pi-compat.json'], neither],
    [['assets/logo.png'], neither],
    [['LICENSE'], neither],
    [[], neither],
    // A change to the CI itself, or to a path nobody mapped, runs everything.
    [['.github/workflows/ci.yml'], both],
    [['.github/actions/ci-scope/action.yml'], both],
    [['unknown-new-dir/file.ts'], both],
  ];
  for (const [files, expected] of cases) assert.deepEqual(decide(files), expected, files.join(', '));
  for (const event of ['push', 'pull_request']) assert.deepEqual(decide(['LICENSE'], event, 'true'), both, `${event}, forced`);
  for (const event of ['workflow_dispatch', 'workflow_call', 'schedule']) assert.deepEqual(decide(['LICENSE'], event), both, event);
});

test('the CLI text scan job follows the list the Rust test reads and runs that test', () => {
  const source = read('manager/tests/cli.rs');
  const roots = [...(source.match(/^    const ROOTS: \[&str; \d+\] = \[\n([\s\S]*?)^    \];/m)?.[1] ?? '').matchAll(/"([^"]+)"/g)].map(match => match[1]);
  assert.ok(roots.includes('docs') && roots.includes('manager/src'), 'ROOTS of text_files in manager/tests/cli.rs');
  const pattern = root => (statSync(new URL(`../${root}`, import.meta.url)).isDirectory() ? `${root}/**` : root);
  assert.deepEqual(filterPatterns(read(actionPath), 'cli_text'), roots.map(pattern));

  const workflow = read('.github/workflows/ci.yml');
  const block = job(workflow, 'cli-text');
  // `--exact` with a name that no test has runs nothing and passes.
  const name = block.match(/^      - run: cargo test --locked --features test-clock --test cli -- --exact (\w+)$/m)?.[1];
  assert.ok(name, 'the job runs one test of manager/tests/cli.rs');
  const body = source.match(new RegExp(`^#\\[test\\]\\nfn ${name}\\(\\) \\{\\n([\\s\\S]*?)^\\}`, 'm'))?.[1];
  assert.ok(body?.includes('text_files(repo)'), `${name} is the test that reads ROOTS`);

  // The toolchain, profile and dependency cache of the manager tests. The
  // job restores that cache and never saves it: it builds less than they do,
  // and after an exact hit on a cache saved from here they would not save
  // theirs.
  const manager = job(workflow, 'manager-tests');
  for (const lines of [
    '      CARGO_PROFILE_DEV_DEBUG: line-tables-only\n',
    '        working-directory: manager\n',
    '      - uses: dtolnay/rust-toolchain@stable\n',
    '          workspaces: manager\n          shared-key: manager-tests-linux-x64\n          cache-on-failure: true\n          cache-bin: false\n',
  ]) {
    assert.ok(manager.includes(lines), `manager-tests: ${lines}`);
    assert.ok(block.includes(lines), `cli-text: ${lines}`);
  }
  assert.match(block, /^          save-if: false$/m, 'the scan job never saves the cache of the manager tests');
});

test('ci.yml only coalesces PR runs and never triggers on push to main', () => {
  const workflow = read('.github/workflows/ci.yml');
  assert.doesNotMatch(workflow, /^  push:/m, 'PR CI must not re-run on push to main');
  const group = workflow.match(/^  group: (.+)$/m)?.[1];
  assert.ok(group);
  const cancel = expression(workflow, 'cancel-in-progress');
  const render = github => group.replace(/\$\{\{ (.+?) \}\}/g, (_, source) => evaluate(source, { github }));
  const pr = { workflow: 'ci.yml', event_name: 'pull_request', event: { pull_request: { number: 42 } }, ref: 'refs/pull/42/merge', run_id: 100 };
  assert.equal(render(pr), render({ ...pr, run_id: 101 }));
  assert.notEqual(render(pr), render({ ...pr, event: { pull_request: { number: 43 } } }));
  assert.equal(evaluate(cancel, { github: pr }), true);
  assert.equal(evaluate(cancel, { github: { ...pr, ref: 'refs/heads/main' } }), false);
  for (const event of ['workflow_dispatch', 'workflow_call']) {
    const github = { workflow: 'ci.yml', event_name: event, event: {}, ref: 'refs/heads/main', run_id: 100 };
    assert.equal(evaluate(cancel, { github }), false);
    assert.notEqual(render(github), render({ ...github, run_id: 101 }));
  }
});

test('CI shares scope, forces explicit build inputs, and gates all Linux PR families', () => {
  const workflow = read('.github/workflows/ci.yml');
  assert.match(workflow, /pull-requests: read/);
  const matrix = job(workflow, 'pi-matrix');
  for (const field of ['code', 'scripts', 'rust', 'rust_src', 'extension', 'eval', 'cli_text']) {
    assert.match(matrix, new RegExp(`${field}: \\$\\{\\{ steps\\.scope\\.outputs\\.${field} \\}\\}`));
  }
  const wants = {
    scripts: o => o.scripts,
    clippy: o => o.rust,
    'manager-tests': o => o.rust,
    'cli-text': o => o.cli_text,
    'extension-compat': o => o.extension,
    'extension-node26': o => o.extension,
    'build-manager': o => o.rust_src || o.extension || o.eval,
    e2e: o => o.rust_src || o.extension || o.eval,
  };
  const combos = [];
  for (const code of [false, true]) {
    for (const rust of [false, true]) {
      for (const rust_src of [false, true]) {
        if (!rust && rust_src) continue;
        for (const extension of [false, true]) {
          for (const evalArea of [false, true]) {
            if (!code && (rust || extension || evalArea)) continue;
            // Docs are text the scan reads, so `cli_text` does not follow `code`.
            for (const cli_text of [false, true]) combos.push({ code, scripts: code, rust, rust_src, extension, eval: evalArea, cli_text });
          }
        }
      }
    }
  }
  for (const [name, want] of Object.entries(wants)) {
    const block = job(workflow, name);
    assert.match(block, name === 'e2e' ? /needs: \[pi-matrix, build-manager\]/ : /needs: pi-matrix/);
    const gate = block.match(/^    if: (.+)$/m)?.[1]?.replace(/^\$\{\{ (.+) \}\}$/, '$1');
    assert.ok(gate, `missing gate: ${name}`);
    for (const combo of combos) {
      const outputs = Object.fromEntries(Object.entries(combo).map(([k, v]) => [k, String(v)]));
      assert.equal(evaluate(gate, { needs: { 'pi-matrix': { outputs } } }), want(combo), `${name} ${JSON.stringify(combo)}`);
    }
    assert.equal(evaluate(gate, { needs: { 'pi-matrix': { outputs: {} } } }), false, `${name} with no outputs`);
  }
});

test('required extension check gates every Linux PR CI family and does not prolong cancelled runs', () => {
  const block = job(read('.github/workflows/ci.yml'), 'extension');
  const families = ['scripts', 'clippy', 'manager-tests', 'cli-text', 'extension-compat', 'extension-node26', 'build-manager', 'e2e'];
  const dependencies = block.match(/^    needs: \[([^\]]+)\]/m)?.[1].split(/,\s*/);
  assert.deepEqual(dependencies, ['pi-matrix', ...families]);
  const gate = expression(block, 'if');
  for (const status of ['success', 'failure', 'cancelled']) {
    assert.equal(evaluate(gate, { cancelled: () => status === 'cancelled' }), status !== 'cancelled');
  }
  const script = block.match(/        run: \|\n((?:          [^\n]*\n)+)/)?.[1].replace(/^          /gm, '');
  assert.ok(script, 'missing required-check shell script');
  const want = o => ({
    scripts: o.scripts,
    clippy: o.rust,
    'manager-tests': o.rust,
    'cli-text': o.cli_text,
    'extension-compat': o.extension,
    'extension-node26': o.extension,
    'build-manager': o.rust_src || o.extension || o.eval,
    e2e: o.rust_src || o.extension || o.eval,
  });
  const fixture = scope => ({
    'pi-matrix': { result: 'success', outputs: Object.fromEntries(Object.entries(scope).map(([k, v]) => [k, String(v)])) },
    ...Object.fromEntries(Object.entries(want(scope)).map(([name, run]) => [name, { result: run ? 'success' : 'skipped' }])),
  });
  const docsWithScan = { code: false, scripts: false, rust: false, rust_src: false, extension: false, eval: false, cli_text: true };
  const testScopes = [
    { code: false, scripts: false, rust: false, rust_src: false, extension: false, eval: false, cli_text: false },
    docsWithScan,
    { code: true, scripts: true, rust: false, rust_src: false, extension: false, eval: false, cli_text: false },
    { code: true, scripts: true, rust: false, rust_src: false, extension: false, eval: false, cli_text: true },
    { code: true, scripts: true, rust: true, rust_src: false, extension: false, eval: false, cli_text: false },
    { code: true, scripts: true, rust: true, rust_src: true, extension: false, eval: false, cli_text: false },
    { code: true, scripts: true, rust: false, rust_src: false, extension: true, eval: false, cli_text: true },
    { code: true, scripts: true, rust: false, rust_src: false, extension: false, eval: true, cli_text: true },
    { code: true, scripts: true, rust: true, rust_src: true, extension: true, eval: true, cli_text: true },
  ];
  for (const scope of testScopes) {
    const okRes = spawnSync('bash', ['--noprofile', '--norc', '-eo', 'pipefail', '-c', script], {
      env: { ...process.env, RESULTS: JSON.stringify(fixture(scope)) },
      encoding: 'utf8',
    });
    assert.equal(okRes.status, 0, `${JSON.stringify(scope)}: ${okRes.stderr}`);
    const badResults = fixture(scope);
    badResults.scripts.result = 'failure';
    const badRes = spawnSync('bash', ['--noprofile', '--norc', '-eo', 'pipefail', '-c', script], {
      env: { ...process.env, RESULTS: JSON.stringify(badResults) },
      encoding: 'utf8',
    });
    assert.notEqual(badRes.status, 0);
  }
  // On a docs-only change the scan is the one job that runs: it has to pass,
  // and the scope has to say whether it was selected.
  const check = results => spawnSync('bash', ['--noprofile', '--norc', '-eo', 'pipefail', '-c', script], {
    env: { ...process.env, RESULTS: JSON.stringify(results) },
    encoding: 'utf8',
  });
  for (const result of ['failure', 'skipped', 'cancelled']) {
    const res = check({ ...fixture(docsWithScan), 'cli-text': { result } });
    assert.notEqual(res.status, 0, `cli-text ${result}`);
    assert.match(res.stderr, /cli-text must be success/, `cli-text ${result}`);
  }
  const unselected = check({ ...fixture({ ...docsWithScan, cli_text: false }), 'cli-text': { result: 'success' } });
  assert.notEqual(unselected.status, 0);
  assert.match(unselected.stderr, /cli-text must be skipped/);
  const undecided = fixture(docsWithScan);
  delete undecided['pi-matrix'].outputs.cli_text;
  const missing = check(undecided);
  assert.notEqual(missing.status, 0);
  assert.match(missing.stderr, /scope decision cli_text must be explicit/);
});

test('upstream-drift.yml runs only on schedule and workflow_dispatch, never on PR or push', () => {
  const workflow = read('.github/workflows/upstream-drift.yml');
  assert.match(workflow, /^  schedule:/m);
  assert.match(workflow, /^  workflow_dispatch:/m);
  assert.doesNotMatch(workflow, /^  pull_request:/m);
  assert.doesNotMatch(workflow, /^  push:/m);
});

test('nightly.yml gates expensive cross-platform jobs on check-changes and avoids starved macos-15 ARM64', () => {
  const workflow = read('.github/workflows/nightly.yml');
  assert.match(workflow, /^  schedule:/m);
  assert.match(workflow, /^  workflow_dispatch:/m);
  assert.doesNotMatch(workflow, /\bmacos-15\b(?!-intel)/, 'nightly must not use starved macos-15 ARM64 pool');
  for (const name of ['clippy', 'manager-tests', 'extension-windows', 'e2e', 'resource-bench']) {
    const block = job(workflow, name);
    assert.match(block, /needs: check-changes/, name);
    assert.match(block, /if: needs\.check-changes\.outputs\.run == 'true'/, name);
  }
});
