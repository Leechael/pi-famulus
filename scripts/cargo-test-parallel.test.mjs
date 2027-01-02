import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { EventEmitter } from 'node:events';
import { SOLO, defaultJobs, parallelArgs, run, runDoctests, runWithRetries, schedule, testBinaries } from './cargo-test-parallel.mjs';

const artifact = (name, kind, test, executable) => JSON.stringify({
  reason: 'compiler-artifact', target: { name, kind: [kind], src_path: `/m/${name}.rs` }, profile: { test }, executable,
});

test('collects exactly the test executables cargo built, including custom harnesses', () => {
  const lines = [
    '{"reason":"build-script-executed","package_id":"x"}',
    artifact('tokio', 'lib', false, null),
    artifact('pi-famulus', 'bin', false, '/t/debug/pi-famulus'), // the CARGO_BIN_EXE, not a test
    artifact('pi_famulus', 'lib', false, null), // the rlib the binary links
    artifact('pi_famulus', 'lib', true, '/t/debug/deps/pi_famulus-1'), // the unit tests
    artifact('pi-famulus', 'bin', true, '/t/debug/deps/pi_famulus-4'), // the binary's own, empty harness
    artifact('intercom', 'test', true, '/t/debug/deps/intercom-2'),
    artifact('platform', 'test', true, '/t/debug/deps/platform-3'),
    '{"reason":"build-finished","success":true}',
    '',
  ];
  assert.deepEqual(testBinaries(lines).map(b => [b.name, b.kind, b.executable]), [
    ['pi_famulus', 'lib', '/t/debug/deps/pi_famulus-1'],
    ['pi-famulus', 'bin', '/t/debug/deps/pi_famulus-4'],
    ['intercom', 'test', '/t/debug/deps/intercom-2'],
    ['platform', 'test', '/t/debug/deps/platform-3'],
  ]);
});

test('runs doctests with the same Cargo arguments after --no-run omitted them', async () => {
  const calls = [];
  const spawnCargo = (command, args, options) => {
    calls.push({ command, args, options });
    const child = new EventEmitter();
    queueMicrotask(() => child.emit('close', 0));
    return child;
  };
  await runDoctests(['--locked', '--features', 'test-clock'], spawnCargo);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].command, 'cargo');
  assert.deepEqual(calls[0].args, ['test', '--locked', '--features', 'test-clock', '--doc']);
  assert.equal(calls[0].options.stdio, 'inherit');
  assert.match(calls[0].options.cwd.replaceAll('\\', '/'), /\/manager$/);
});

test('a doctest failure fails the parallel suite', async () => {
  const spawnCargo = () => {
    const child = new EventEmitter();
    queueMicrotask(() => child.emit('close', 101));
    return child;
  };
  await assert.rejects(runDoctests(['--locked'], spawnCargo), /cargo test --doc exited 101/);
});

test('schedules every binary once: longest first, load-sensitive suites alone at the end', () => {
  // `pi_famulus` is the library's unit-test harness (weighted, 35s);
  // `pi-famulus` is the binary's empty one, which sorts with the unknowns.
  const names = ['cli', 'timing_canary', 'backpressure', 'zzz_new', 'intercom', 'lifecycle_adversarial', 'lifecycle_stress', 'pi-famulus', 'pi_famulus'];
  const { parallel, solo } = schedule(names.map(name => ({ name })));
  assert.deepEqual(parallel.map(b => b.name), ['intercom', 'pi_famulus', 'cli', 'pi-famulus', 'zzz_new']);
  assert.deepEqual(solo.map(b => b.name), ['lifecycle_stress', 'lifecycle_adversarial', 'backpressure', 'timing_canary']);
  assert.equal(parallel.length + solo.length, names.length);
});

test('every suite that documents a wall-clock or CPU-saturation contract runs alone', () => {
  // backpressure was split out so its latency bound never measures the CPU
  // burners, which live alone in lifecycle_stress; lifecycle_adversarial and
  // timing_canary pin real durations.
  const header = readFileSync(new URL('../manager/tests/backpressure.rs', import.meta.url), 'utf8').replaceAll('\r\n', '\n');
  assert.match(header, /lifecycle_stress deliberately\n\/\/! saturates every CPU/);
  for (const name of ['lifecycle_stress', 'lifecycle_adversarial', 'backpressure', 'timing_canary']) assert.ok(SOLO.includes(name), name);
});

test('overlaps binaries on Unix but keeps Windows sequential', () => {
  assert.equal(defaultJobs('win32', 4), 1);
  assert.equal(defaultJobs('darwin', 3), 3);
  assert.equal(defaultJobs('linux', 1), 2);
  assert.equal(defaultJobs('linux', 64), 3);
});

test('overlapping harnesses share CPUs, giving spare threads to the longest suites', () => {
  const args = (cpus, jobs) => Array.from({ length: jobs }, (_, slot) => parallelArgs('cli', slot, jobs, cpus, {}));
  assert.deepEqual(args(10, 3), [['--test-threads=4'], ['--test-threads=3'], ['--test-threads=3']]);
  assert.deepEqual(args(4, 2), [['--test-threads=2'], ['--test-threads=2']]);
  assert.deepEqual(args(1, 2), [['--test-threads=1'], ['--test-threads=1']]);
  assert.deepEqual(args(4, 1), [[]]);
  assert.deepEqual(parallelArgs('cli', 0, 3, 10, { RUST_TEST_THREADS: '2' }), []);
});

test('the library tests, which mostly wait, get more tests in flight than their CPU share', () => {
  assert.deepEqual(parallelArgs('pi_famulus', 1, 3, 4, {}), ['--test-threads=4']);
  assert.deepEqual(parallelArgs('pi_famulus', 0, 3, 64, {}), ['--test-threads=22']);
  assert.deepEqual(parallelArgs('pi-famulus', 1, 3, 4, {}), ['--test-threads=1']);
  assert.deepEqual(parallelArgs('pi_famulus', 0, 3, 4, { RUST_TEST_THREADS: '1' }), []);
  assert.deepEqual(parallelArgs('pi_famulus', 0, 1, 4, {}), []);
});

test('a process a test leaves behind holding stdout does not hang the run', { skip: process.platform === 'win32' }, async () => {
  // The "test binary" prints, leaves a 30s sleeper holding its stdout and
  // stderr, and exits 0 at once: as cargo does, finish on exit, not on EOF.
  const started = Date.now();
  const result = await run({ name: 'leaky', kind: 'test', src: 'x', executable: '/bin/sh' }, ['-c', 'echo before; sleep 30 & echo after']);
  assert.ok(Date.now() - started < 10_000, `waited ${Date.now() - started}ms for a leaked descendant`);
  assert.equal(result.code, 0);
  assert.match(result.output, /before\nafter\n/);
});

test('a failing or missing binary fails without hanging', async () => {
  const failed = await run({ name: 'f', kind: 'test', src: 'x', executable: process.execPath }, ['-e', 'console.log("out"); process.exit(101)']);
  assert.equal(failed.code, 101);
  assert.match(failed.output, /out/);
  const missing = await run({ name: 'm', kind: 'test', src: 'x', executable: '/nonexistent/test-binary' });
  assert.ok(missing.error);
});

test('a hung binary is killed and reported with its output and a process snapshot', { skip: process.platform === 'win32' }, async () => {
  const result = await run({ name: 'hung', kind: 'test', src: 'x', executable: '/bin/sh' }, ['-c', 'echo test slow ... has been running for over 60 seconds; exec sleep 60'], 1);
  assert.equal(result.timedOut, true);
  assert.equal(result.signal, 'SIGKILL');
  assert.ok(result.seconds < 30, `took ${result.seconds}s`);
  assert.match(result.output, /has been running for over 60 seconds/);
  assert.match(result.output, /timed out after 1s; state before the kill:\n--- processes\n/);
});

test('runWithRetries marks flaky passes, respects retry cap, and never retries timeouts', async () => {
  const binary = { name: 'intercom', kind: 'test', src: '/m/intercom.rs', executable: '/bin/true' };
  let calls = 0;
  const clean = await runWithRetries(binary, {
    retries: 1,
    runner: async () => { calls++; return { ...binary, code: 0, signal: null, error: null, timedOut: false, seconds: 1, output: '' }; },
  });
  assert.equal(calls, 1);
  assert.equal(clean.attempts, 1);
  assert.equal(clean.flaky, false);

  calls = 0;
  const flaky = await runWithRetries(binary, {
    retries: 1,
    runner: async () => {
      calls++;
      return { ...binary, code: calls === 1 ? 101 : 0, signal: null, error: null, timedOut: false, seconds: 1, output: '' };
    },
  });
  assert.equal(calls, 2);
  assert.equal(flaky.attempts, 2);
  assert.equal(flaky.flaky, true);
  assert.equal(flaky.code, 0);

  calls = 0;
  const hardFail = await runWithRetries(binary, {
    retries: 1,
    runner: async () => { calls++; return { ...binary, code: 101, signal: null, error: null, timedOut: false, seconds: 1, output: '' }; },
  });
  assert.equal(calls, 2);
  assert.equal(hardFail.attempts, 2);
  assert.equal(hardFail.flaky, false);
  assert.equal(hardFail.code, 101);

  calls = 0;
  const timedOut = await runWithRetries(binary, {
    retries: 2,
    runner: async () => { calls++; return { ...binary, code: null, signal: 'SIGKILL', error: null, timedOut: true, seconds: 1, output: '' }; },
  });
  assert.equal(calls, 1);
  assert.equal(timedOut.attempts, 1);
  assert.equal(timedOut.flaky, false);
  assert.equal(timedOut.timedOut, true);
});
