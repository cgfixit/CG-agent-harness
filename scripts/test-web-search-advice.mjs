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

// Every case uses the same display text, so wording cannot select an action.
const provider = (primary, automatic) => ({search_provider:'Selected provider', search_selection:{primary, automatic}});
const AUTO_PUBLIC = provider('google-public', true), FORCED = provider('google-public', false);
const SERPAPI = provider('google-serpapi', true), TAVILY = provider('tavily', false);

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

const keywordRow = providerStatus => {
  tables.length = 0;
  context.renderWebStatus({...providerStatus, mode:'allowlist', allowlist:[], blocked:[], limits:{}});
  return tables[0].find(([field]) => field === 'keyword search')[1];
};
assert.match(keywordRow(AUTO_PUBLIC), /or a SerpAPI key in API Keys$/, 'keyless auto still offers a key');
assert.match(keywordRow(FORCED), /needs \/web allow https:\/\/www\.google\.com\/\*; saved search keys are not used$/);
assert.ok(!/SerpAPI key/.test(keywordRow(FORCED)), 'forced public Google offers no key');
assert.match(keywordRow(SERPAPI), /needs no URL rule/);

const readiness = async providerStatus => {
  context.webStatus = {enabled:true, mode:'allowlist', allowlist:[], blocked:[], ...providerStatus};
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
for (const paid of [SERPAPI, TAVILY]) {
  assert.match(keywordRow(paid), /needs no URL rule/);
  assert.equal((await readiness(paid)).value, 'search only');
}
// A block wins over every allow rule: the row and chip follow the server's
// public_google view (web_google.rs public_google_status) and never offer an
// allow rule for a blocked host.
const WWW = 'https://www.google.com', APEX = 'https://google.com';
const both = {permitted:false, blocked:[WWW, APEX], allow:null}, one = {permitted:false, blocked:[WWW], allow:APEX + '/*'};
const rowWith = (providerStatus, google) => {
  tables.length = 0;
  context.renderWebStatus({...providerStatus, mode:'allowlist', allowlist:[], blocked:[], limits:{}, public_google:google});
  return tables[0].find(([field]) => field === 'keyword search')[1];
};
for (const providerStatus of [AUTO_PUBLIC, FORCED]) {
  const blocked = rowWith(providerStatus, both);
  assert.match(blocked, /needs \/web unblock \(a block rule covers https:\/\/www\.google\.com and https:\/\/google\.com; an allow rule cannot override it\)/);
  assert.ok(!blocked.includes('/web allow'), 'a blocked Google is never offered an allow rule: ' + blocked);
  assert.match(rowWith(providerStatus, one), /needs \/web allow https:\/\/google\.com\/\* \(a block rule covers https:\/\/www\.google\.com\)/);
  assert.equal(rowWith(providerStatus, {blocked:[], allow:WWW + '/*'}), keywordRow(providerStatus), 'nothing blocked: the advice is unchanged');
}
assert.match(rowWith(AUTO_PUBLIC, both), /or a SerpAPI key in API Keys$/, 'keyless auto still offers a key');
assert.match(rowWith(FORCED, both), /saved search keys are not used$/);
const chipWith = async (providerStatus, google) => {
  context.webStatus = {enabled:true, mode:'allowlist', allowlist:[], blocked:[], ...providerStatus, public_google:google};
  await context.refreshReadiness({model:'m', base_url:null});
  return chips.hWeb.detail;
};
for (const providerStatus of [AUTO_PUBLIC, FORCED]) {
  const detail = await chipWith(providerStatus, both);
  assert.match(detail, /\/web unblock/);
  assert.ok(!detail.includes('/web allow https://www.google.com/*'), detail);
}
assert.ok(!/SerpAPI/.test(await chipWith(FORCED, both)), 'forced public Google offers no key');
// A rule that already permits public Google (a fresh home seeds
// https://www.google.com/*) is never asked for again, and a chip with URL rules
// says search is on only when public Google search is actually permitted.
const open = {permitted:true, blocked:[], allow:WWW + '/*'}, refused = {permitted:false, blocked:[], allow:WWW + '/*'};
assert.equal(rowWith(AUTO_PUBLIC, open), AUTO_PUBLIC.search_provider + ' — the URL policy permits public Google search');
assert.equal(rowWith(FORCED, open), FORCED.search_provider + ' — the URL policy permits public Google search; saved search keys are not used');
for (const providerStatus of [AUTO_PUBLIC, FORCED]) assert.equal(rowWith(providerStatus, refused), keywordRow(providerStatus), 'not permitted, nothing blocked: the allow advice stays');
assert.match(rowWith(SERPAPI, refused), /needs no URL rule/, 'a keyed provider ignores public Google');
const ruledChip = async (providerStatus, google) => {
  context.webStatus = {enabled:true, mode:'allowlist', allowlist:['https://example.org/*'], blocked:[], ...providerStatus, public_google:google};
  await context.refreshReadiness({model:'m', base_url:null});
  return chips.hWeb;
};
for (const providerStatus of [AUTO_PUBLIC, FORCED]) {
  const chip = await ruledChip(providerStatus, refused);
  assert.equal(chip.state, 'warn');
  assert.match(chip.detail, /keyword search is refused: public Google needs \/web allow https:\/\/www\.google\.com\/\*/);
  assert.equal((await ruledChip(providerStatus, open)).state, 'ok');
  assert.match((await ruledChip(providerStatus, both)).detail, /needs \/web unblock/);
}
assert.match((await ruledChip(AUTO_PUBLIC, refused)).detail, /or add a SerpAPI key in API Keys\.$/);
assert.ok(!/SerpAPI/.test((await ruledChip(FORCED, refused)).detail), 'forced public Google offers no key');
assert.equal((await ruledChip(SERPAPI, refused)).state, 'ok', 'a keyed provider searches without public Google');
assert.equal((await ruledChip(AUTO_PUBLIC, undefined)).state, 'ok', 'a status without public_google keeps the old chip');
// A saved key that cannot be read: the server names no provider and its text is
// the remedy, so neither the row nor the chip offers a URL rule or a new key.
const UNREADABLE = {search_provider:'Cannot read the saved search key. Check API Keys', search_selection:{primary:null, automatic:true}};
assert.equal(rowWith(UNREADABLE, refused), UNREADABLE.search_provider + ' — keyword search is refused until it can be read');
for (const chip of [await ruledChip(UNREADABLE, refused), await ruledChip(UNREADABLE, open), await readiness(UNREADABLE)]) {
  assert.deepEqual([chip.state, chip.value], ['warn', 'search refused']);
  assert.ok(chip.detail.startsWith(UNREADABLE.search_provider + '. '), chip.detail);
  assert.ok(!/SerpAPI|google\.com/.test(chip.detail), 'no rule or new key fixes an unreadable key: ' + chip.detail);
}
console.log('web search advice: ok');
