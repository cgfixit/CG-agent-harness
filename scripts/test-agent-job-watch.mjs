// Exercise the shipped watchAgentJob against the finish-then-annotate window.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
const html = readFileSync(new URL('../assets/static/harness.html', import.meta.url), 'utf8');
const start = html.indexOf('let agentWatchGeneration = 0;');
const end = html.indexOf('/* /web research runs as a server-side job', start);
assert.ok(start !== -1 && end > start, 'agent job watcher is present in the console');
const source = html.slice(start, end);

async function watch(polls, {bumpRevisionOnWait} = {}) {
  const shown = [], waits = [], lines = [];
  let served = 0;
  const ctx = vm.createContext({
    URLSearchParams, location: {hash: ''}, history: {replaceState() {}}, sessionRevision: 1,
    setTimeout: (fn, ms) => { waits.push(ms); if (ms === bumpRevisionOnWait) ctx.sessionRevision++; fn(); },
    sys: (text) => lines.push(String(text)),
    agentRecord: (r) => r.parsed || null, showAgentRecord() {},
    showMemoryAttempt: (attempt, chat) => shown.push({attempt, chat}),
    refreshMemoryProposals() {}, $: () => ({classList: {contains: () => false}}),
    api: async (path) => {
      if (path === '/api/agent/checks') return {poll_interval_ms: 1000};
      return polls[Math.min(served++, polls.length - 1)];
    },
  });
  vm.runInContext(source + ';this.watchAgentJob=watchAgentJob;', ctx);
  await ctx.watchAgentJob('a'.repeat(32));
  return {shown, waits, lines, served};
}

const receipt = {queued: true, run_id: 'r1'};
const done = (extra) => ({status: 'finished', result: {ok: true, parsed: {status: 'pending_decision'}, ...extra}});

// The race: the first terminal poll lands before the receipt is annotated.
let r = await watch([{status: 'running'}, done(), done({memory_suggestion: receipt})]);
assert.equal(r.shown.length, 1);
assert.deepEqual(r.shown[0].attempt, receipt, 'the memory notice uses the annotated receipt');
assert.deepEqual(r.waits, [1000, 150], 'one short receipt wait after the normal poll interval');
assert.equal(r.lines.filter(l => l.endsWith(': finished')).length, 1, 'status line is printed once');

// A failed run also gets its receipt (run_not_successful) after annotate.
r = await watch([{status: 'failed', result: {ok: false}}, {status: 'failed', result: {ok: false, memory_suggestion: {queued: false, reason: 'run_not_successful'}}}]);
assert.equal(r.shown[0].attempt.reason, 'run_not_successful');

// Bounded: an older job with no receipt renders after the backoff, not forever.
r = await watch([done()]);
assert.deepEqual(r.waits, [150, 300, 600, 1200]);
assert.equal(r.served, 5);
assert.equal(r.shown.length, 1);
assert.equal(r.shown[0].attempt, undefined);

// No wait when annotate cannot run: an error, or a non-finished terminal state.
for (const job of [{...done(), error: {detail: {code: 'JOB_PERSIST_FAILED'}}}, {status: 'cancelled', result: {ok: false}}, {status: 'interrupted'}]) {
  r = await watch([job]);
  assert.deepEqual(r.waits, [], job.status);
  assert.equal(r.served, 1, job.status);
}

// A session change during the receipt wait still drops the render.
r = await watch([done(), done({memory_suggestion: receipt})], {bumpRevisionOnWait: 150});
assert.equal(r.shown.length, 0, 'stale watcher renders nothing');
assert.equal(r.served, 1, 'no poll after the session changed');
console.log('agent job watch: receipt wait, bounded backoff, no-wait terminal states and stale drop passed');
