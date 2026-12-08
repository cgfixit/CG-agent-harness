// Web search setup advice (#1311): forced public Google never offers a key it does
// not read, and no hint, row or chip offers an allow rule that a block overrides.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
const html = readFileSync(new URL('../assets/static/harness.html', import.meta.url), 'utf8');
const between = (start, end) => {
  const from = html.indexOf(start), to = html.indexOf(end, from);
  assert.ok(from >= 0 && to > from, 'console markers must bound the slice: ' + start + ' … ' + end);
  return html.slice(from, to);
};

// The server's labels (src/server/web_provider.rs SearchProvider::describe).
const AUTO_PUBLIC = 'public Google (may require JavaScript/CAPTCHA)';
const FORCED = 'public Google (web.search.provider: google-public; may require JavaScript/CAPTCHA)';
const SERPAPI = 'Google via SerpAPI';
const rust = readFileSync(new URL('../src/server/web_provider.rs', import.meta.url), 'utf8');
for (const label of [AUTO_PUBLIC, FORCED, SERPAPI]) assert.ok(rust.includes('"' + label + '"'), 'server label drifted: ' + label);

const tables = [], chips = {};
const context = vm.createContext({
  document:{createElement:() => ({appendChild() {}, textContent:''})},
  table:rows => { tables.push(rows); return {}; },
  window:{}, readinessRevision:0, commandButton:() => ({}),
  paintWebMode() {}, paintChip:(id, state, value, detail) => { chips[id] = {state, value, detail}; },
  api:async () => context.webStatus,
});
vm.runInContext(between('const WEB_TOOL_NEXT_STEP = {', 'function renderWebCoverage('), context);
vm.runInContext(between('async function refreshReadiness(s) {', 'async function refreshStatus() {'), context);

const hint = vm.runInContext('WEB_TOOL_NEXT_STEP.WEB_GOOGLE_PERMISSION', context);
assert.ok(!/SerpAPI|key/i.test(hint), 'a refused Google search hint offers no key: ' + hint);
assert.ok(!hint.includes('/web allow'), 'a block wins over any allow rule, so the hint names none: ' + hint);
assert.match(hint, /\/web status/);

const keywordRow = label => {
  tables.length = 0;
  context.renderWebStatus({search_provider:label, mode:'allowlist', allowlist:[], blocked:[], limits:{}});
  return tables[0].find(([field]) => field === 'keyword search')[1];
};
assert.match(keywordRow(AUTO_PUBLIC), /or a SerpAPI key in API Keys$/, 'keyless auto still offers a key');
assert.match(keywordRow(FORCED), /needs \/web allow https:\/\/www\.google\.com\/\*; saved search keys are not used$/);
assert.ok(!/SerpAPI key/.test(keywordRow(FORCED)), 'forced public Google offers no key');
assert.match(keywordRow(SERPAPI), /needs no URL rule/);

const readiness = async label => {
  context.webStatus = {enabled:true, mode:'allowlist', allowlist:[], blocked:[], search_provider:label};
  await context.refreshReadiness({model:'m', base_url:null});
  return chips.hWeb;
};
const keyless = await readiness(AUTO_PUBLIC);
assert.equal(keyless.value, 'not configured');
assert.match(keyless.detail, /Add a SerpAPI key in API Keys/, 'keyless auto still offers a key');
const forced = await readiness(FORCED);
assert.equal(forced.value, 'not configured');
assert.ok(!/SerpAPI|Add a .*key/.test(forced.detail), 'forced public Google offers no key: ' + forced.detail);
assert.match(forced.detail, /\/web allow https:\/\/www\.google\.com\/\*/);
assert.equal((await readiness(SERPAPI)).value, 'search only');
// A block wins over every allow rule: the row and chip follow the server's
// public_google view (web_google.rs public_google_status) and never offer an
// allow rule for a blocked host.
const WWW = 'https://www.google.com', APEX = 'https://google.com';
const both = {permitted:false, blocked:[WWW, APEX], allow:null}, one = {permitted:false, blocked:[WWW], allow:APEX + '/*'};
const rowWith = (label, google) => {
  tables.length = 0;
  context.renderWebStatus({search_provider:label, mode:'allowlist', allowlist:[], blocked:[], limits:{}, public_google:google});
  return tables[0].find(([field]) => field === 'keyword search')[1];
};
for (const label of [AUTO_PUBLIC, FORCED]) {
  const blocked = rowWith(label, both);
  assert.match(blocked, /needs \/web unblock \(a block rule covers https:\/\/www\.google\.com and https:\/\/google\.com; an allow rule cannot override it\)/);
  assert.ok(!blocked.includes('/web allow'), 'a blocked Google is never offered an allow rule: ' + blocked);
  assert.match(rowWith(label, one), /needs \/web allow https:\/\/google\.com\/\* \(a block rule covers https:\/\/www\.google\.com\)/);
  assert.equal(rowWith(label, {blocked:[], allow:WWW + '/*'}), keywordRow(label), 'nothing blocked: the advice is unchanged');
}
assert.match(rowWith(AUTO_PUBLIC, both), /or a SerpAPI key in API Keys$/, 'keyless auto still offers a key');
assert.match(rowWith(FORCED, both), /saved search keys are not used$/);
const chipWith = async (label, google) => {
  context.webStatus = {enabled:true, mode:'allowlist', allowlist:[], blocked:[], search_provider:label, public_google:google};
  await context.refreshReadiness({model:'m', base_url:null});
  return chips.hWeb.detail;
};
for (const label of [AUTO_PUBLIC, FORCED]) {
  const detail = await chipWith(label, both);
  assert.match(detail, /\/web unblock/);
  assert.ok(!detail.includes('/web allow https://www.google.com/*'), detail);
}
assert.ok(!/SerpAPI/.test(await chipWith(FORCED, both)), 'forced public Google offers no key');
// A rule that already permits public Google (a fresh home seeds
// https://www.google.com/*) is never asked for again, and a chip with URL rules
// says search is on only when public Google search is actually permitted.
const open = {permitted:true, blocked:[], allow:WWW + '/*'}, refused = {permitted:false, blocked:[], allow:WWW + '/*'};
assert.equal(rowWith(AUTO_PUBLIC, open), AUTO_PUBLIC + ' — the URL policy permits public Google search');
assert.equal(rowWith(FORCED, open), FORCED + ' — the URL policy permits public Google search; saved search keys are not used');
for (const label of [AUTO_PUBLIC, FORCED]) assert.equal(rowWith(label, refused), keywordRow(label), 'not permitted, nothing blocked: the allow advice stays');
assert.match(rowWith(SERPAPI, refused), /needs no URL rule/, 'a keyed provider ignores public Google');
const ruledChip = async (label, google) => {
  context.webStatus = {enabled:true, mode:'allowlist', allowlist:['https://example.org/*'], blocked:[], search_provider:label, public_google:google};
  await context.refreshReadiness({model:'m', base_url:null});
  return chips.hWeb;
};
for (const label of [AUTO_PUBLIC, FORCED]) {
  const chip = await ruledChip(label, refused);
  assert.equal(chip.state, 'warn');
  assert.match(chip.detail, /keyword search is refused: public Google needs \/web allow https:\/\/www\.google\.com\/\*/);
  assert.equal((await ruledChip(label, open)).state, 'ok');
  assert.match((await ruledChip(label, both)).detail, /needs \/web unblock/);
}
assert.match((await ruledChip(AUTO_PUBLIC, refused)).detail, /or add a SerpAPI key in API Keys\.$/);
assert.ok(!/SerpAPI/.test((await ruledChip(FORCED, refused)).detail), 'forced public Google offers no key');
assert.equal((await ruledChip(SERPAPI, refused)).state, 'ok', 'a keyed provider searches without public Google');
assert.equal((await ruledChip(AUTO_PUBLIC, undefined)).state, 'ok', 'a status without public_google keeps the old chip');
console.log('web search advice: ok');
