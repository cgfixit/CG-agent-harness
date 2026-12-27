// Exercise the real console review handlers without running jobs or publishing.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
const html = readFileSync(process.env.CGAH_CONSOLE || new URL('../assets/static/harness.html', import.meta.url), 'utf8');
const source = (start, end) => {
  const from = html.indexOf(start), to = html.indexOf(end, from);
  assert.ok(from >= 0 && to > from, 'missing source boundaries: ' + start + ' … ' + end);
  return html.slice(from, to);
};
const nodes = new Map(), messages = [], calls = [];
let analyticsClears = 0, scheduleClears = 0, notificationClears = 0;
const headerStates = [], clearedTimers = []; let headersAtLogoutRequest = null;
const node = id => {
  if (!nodes.has(id)) nodes.set(id, {value:'', files:[], textContent:'', close(){this.open=false;}, replaceChildren(){this.textContent='';},
    removeAttribute(name){delete this[name];}, addEventListener(event, handler){this[event]=handler;}});
  return nodes.get(id);
};
const createElement = tagName => ({
  tagName, children:[], textContent:'',
  appendChild(child){this.children.push(child);},
});
const context = vm.createContext({
  document:{getElementById:node, createElement}, $:node, window:{}, TextEncoder,
  can:()=>true, setCaps(){},
  stream:node('stream'), hAuthLogout:node('logout'), CSRF_TOKEN:'fixture',
  reviewRevision:0, sessionRevision:1, netconnectRevision:0, sessionClearing:false, agentWatchGeneration:0,
  clearTimeout:timer=>clearedTimers.push(timer), memoryRefreshTimer:'pending-memory-poll', memoryViewRevision:0, memoryRefreshBusy:true,
  memoryOwner:'previous-owner', suggestionNoticeSession:'fixture-session',
  pendingAgentRun:null, shownAgentDiffs:new Map(), reviewedSoulProposal:null,
  currentSession:'fixture-session', sessionGoal:'fixture goal', promptHistory:{},
  sessionSearchQuery:'private transcript query', sessionSearchSeq:7,
  setComposer(text){context.input.value=text;},
  input:node('input'), loopAuto:false, retryAttachmentIds:null, stopLoop(){}, paintGoalLoop(){}, resetScheduleReview(){++scheduleClears;}, resetNotificationView(){++notificationClears;},
  currentStyle:'off', currentStyleIssue:null, inflightChat:null, sendBtn:{disabled:false},
  isLoopStopCommand:()=>false, AGENT_CLI_TIMEOUT_MS:100, AGENT_STATUS_TIMEOUT_MS:100, AGENT_WRITE_TIMEOUT_MS:100, sys:text=>messages.push(text), table:rows=>JSON.stringify(rows),
  abortInflightSearch(){}, clearPendingAttachments(){}, clearAnalytics(){++analyticsClears;}, paintStyle(){},
  refreshHeaderFeatures(usable){headerStates.push(usable);},
  refreshStatus:async()=>{}, refreshHarnessAuth:async()=>{},
  fetchWithTimeout:async()=>{headersAtLogoutRequest=[...headerStates];return {ok:true};}, agentRecord:result=>result.parsed,
  api:async(...args)=>{calls.push(args);return context.respond(...args);},
});
vm.runInContext([
  source('function renderWebCoverage(', '/* ── API ── */'),
  source('let notesViewRevision =', 'async function withNotesDialog('),
  source('function setCurrentSession(', 'let promptHistory ='),
  source('let sessionTokenRevision =', 'async function refreshStatus()'),
  source('const reviewedPRBodies =', 'function isReviewableAgentDiff('),
  source('function isReviewableAgentDiff(', "$('sessionClearCancel')"),
  source('async function runSlash(', '/* ── chat ── */'),
  source('async function runSlashMaybeFuzzy(', '/* ── wiring ── */'),
  source('async function watchAgentJob(', 'function showPendingAgentRun('),
  source('function showPendingAgentRun(', "agentPlanInput.addEventListener('change'"),
  source('function resetAccountView(', 'function showSignIn('),
  source('function paintPendingCount(', 'function sameMemoryOwner('),
  source('if (hAuthLogout) {', 'function openPasswordChange('),
].join('\n'), context);
const run = code => vm.runInContext(code, context);
const seed = () => run(`pendingAgentRun={branch:'codex/review',instruction:'reviewed instruction',read_files:[]}; shownAgentDiffs.set('run','diff'); reviewedPRBodies.set('run','reviewed body'); prBodyTarget='run'; reviewedSoulProposal={id:'proposal',revision:'one'};`);
const reset = () => {
  assert.equal(context.pendingAgentRun,null);
  assert.equal(context.shownAgentDiffs.size,0);
  assert.equal(context.reviewedSoulProposal,null);
  assert.equal(run('reviewedPRBodies.size'),0);
  assert.equal(run('prBodyTarget'),'');
};
seed(); context.clearTranscript(); reset();
seed(); await context.hAuthLogout.click(); reset();
assert.equal(context.sessionSearchQuery, '', 'logout clears the previous account search query');
assert.equal(context.sessionSearchSeq, 8, 'logout invalidates pending transcript searches');
assert.deepEqual(clearedTimers, ['pending-memory-poll'], 'logout cancels the old account memory poll');
assert.equal(context.memoryViewRevision, 1, 'logout invalidates in-flight memory replies');
assert.equal(context.memoryRefreshBusy, false);
assert.equal(context.memoryOwner, null);
assert.equal(context.suggestionNoticeSession, null);
assert.equal(analyticsClears, 1, 'logout must invalidate analytics');
assert.equal(context.netconnectRevision, 1, 'logout must drop in-flight LAN panel replies');
assert.deepEqual(headersAtLogoutRequest, [false], 'logout must hide header automation buttons before its request');
assert.equal(scheduleClears, 2, 'clear transcript and logout must invalidate schedule review');
assert.equal(notificationClears, 2, 'clear transcript and logout must invalidate delivery rows');
assert.equal(context.currentSession,null);
assert.equal(context.sessionGoal,'');
assert.equal(context.input.value,'');
context.respond = () => {throw new Error('hidden reviews must refuse before any request');};
calls.length=0;
for (const line of ['/agent confirm reason','/agent publish run reason','/soul apply proposal reason']) await context.runSlash(line);
assert.equal(calls.length,0,'cleared reviews cannot authorize writes');

const deferred = () => {let resolve;const promise=new Promise(r=>{resolve=r;});return {promise,resolve};};
const proposal={id:'proposal',revision:'one'};
const record={run_id:'run',status:'pending_decision',diff:'complete fixture diff'};
for (const [line,reply] of [
  ['/soul review proposal',proposal],
  ['/agent run codex/review instruction',{capabilities:{jobs:true},default_profile:'cargo-test'}],
  ['/agent status run',{parsed:record}],
  ['/agent approve run reason',{parsed:record}],
  ['/goal stage codex/review',{request:{instruction:'late request'}}],
  ['/goal task',{status:'staged',stage:{request:{instruction:'late request'}}}],
]) {
  const pending=deferred();context.respond=()=>pending.promise;
  context.currentSession='fixture-session';context.sessionGoal='fixture goal';
  context.shownAgentDiffs.set('run',record.diff);
  calls.length=0;
  const request=context.runSlash(line);
  context.clearTranscript();pending.resolve(reply);await request;
  reset();assert.equal(calls.length,1,'stale approval must not send a decision: '+line);
}

// A delayed fixed-check selection cannot mutate a newly staged request.
seed();
const checkReply=deferred();context.respond=()=>checkReply.promise;
const selectingCheck=context.runSlash('/skill check:ruff');
context.clearTranscript();
context.pendingAgentRun={checks:['cargo-test'],read_files:[]};
checkReply.resolve({profile:'ruff'});await selectingCheck;
assert.deepEqual(context.pendingAgentRun.checks,['cargo-test']);
context.respond=()=>({profile:'ruff'});await context.runSlash('/skill check:ruff');
assert.equal(context.pendingAgentRun.checks[0],'ruff','fresh fixed-check selection still works');
context.clearTranscript();

// A local file can finish reading after logout or /clear, without another API.
run("prBodyTarget='run'");
const fileRead=deferred();
node('agentPRBodyFile').files=[{size:12,text:()=>fileRead.promise}];
const loading=node('agentPRBodyFile').change();
context.clearTranscript();fileRead.resolve('late PR body');await loading;reset();

// An in-flight job poll must not display and authorize a diff after clearing.
const poll=deferred(), pollStarted=deferred();
context.respond=path=>{if(path==='/api/agent/checks')return {poll_interval_ms:1};pollStarted.resolve();return poll.promise;};
const watching=context.watchAgentJob('job');await pollStarted.promise;
assert.equal(calls.at(-1)[0],'/api/agent/jobs/job','the deferred job response must be in flight');
context.clearTranscript();poll.resolve({status:'finished',result:{parsed:record}});await watching;reset();

// An in-flight research poll must not render the previous account's answer.
const researchPoll=deferred(), researchStarted=deferred();
context.respond=path=>{researchStarted.resolve(path);return researchPoll.promise;};
const researching=context.watchResearchJob('rjob');
assert.equal(await researchStarted.promise,'/api/web/research/jobs/rjob','the deferred research response must be in flight');
messages.length=0;context.resetAccountView();
researchPoll.resolve({status:'finished',question:'old question',result:{model:'old-account-model',answer:{supported:[{text:'old account claim',citations:[]}]},passages:[],warnings:[],usage:{calls:[{phase:'synthesis'}]}}});
await researching;
assert.deepEqual(messages.filter(m=>/old|research/.test(String(m))),[],'an account reset drops the old account research reply');
// A current synthesized reply renders its model, citation, sources and coverage.
context.respond=()=>({status:'finished',question:'q',result:{
  model:'same-account-model',
  answer:{supported:[{text:'current claim',citations:[{id:'S1',quote:'exact source'}]}]},
  passages:[{id:'S1',url:'https://example.com/',text:'exact source'}],warnings:[],
  usage:{calls:[{phase:'planner'},{phase:'synthesis'}]},
}});
messages.length=0;await context.watchResearchJob('rjob');
assert.ok(messages.includes('Research synthesis model same-account-model'));
assert.ok(messages.includes('supported\ncurrent claim\n[S1] “exact source”'));
assert.ok(messages.some(m=>m?.children?.[0]?.textContent==='Sources and original extracts (1)'));
assert.ok(messages.some(m=>m?.children?.[0]?.textContent?.startsWith('0 pages read')));
assert.ok(!messages.some(m=>String(m).includes('monitoring paused')));

// A provider refusal still renders its warning and attributes no synthesis.
context.respond=()=>({status:'finished',question:'q',result:{
  model:'configured-model',answer:{missing:[]},passages:[],warnings:['WEB_SEARCH_KEY_MISSING'],
  usage:{calls:[]},
}});
messages.length=0;await context.watchResearchJob('rjob');
assert.ok(messages.includes('Warnings: WEB_SEARCH_KEY_MISSING'));
assert.ok(!messages.some(m=>/configured-model|^Missing:|monitoring paused/.test(String(m))));
assert.ok(messages.some(m=>m?.children?.[0]?.textContent==='Sources and original extracts (0)'));

// Positive controls: fresh visible review and explicit approval still work.
context.respond=()=>proposal;await context.runSlash('/soul review proposal');
assert.equal(context.reviewedSoulProposal.id,'proposal');
context.respond=()=>({parsed:record});await context.runSlash('/agent status run');
assert.equal(context.shownAgentDiffs.get('run'),record.diff);
calls.length=0;await context.runSlash('/agent approve run reason');
assert.equal(calls[1][0],'/api/agent/runs/run/decision');
assert.equal(calls[1][2].confirm,true);
run("prBodyTarget='run'");node('agentPRBodyFile').files=[{size:12,text:async()=>'fresh PR body'}];
await node('agentPRBodyFile').change();assert.equal(run("reviewedPRBodies.get('run')"),'fresh PR body');
console.log('review reset: logout, clear, stale requests/files/polls, write refusal and fresh review passed');

// Parsing is asynchronous too: a command cannot acquire a new session/account
// or survive clearing its originating view while its parse response is pending.
for (const boundary of ['session', 'review']) {
  const pending=deferred(); calls.length=0;
  context.respond=path=>path==='/api/slash/parse'?pending.promise:{count:0};
  const command=context.runSlashMaybeFuzzy('/memory clear');
  if(boundary==='session') context.sessionRevision++; else context.clearTranscript();
  pending.resolve({kind:'dispatch',dispatch:true,canonical:'/memory clear'});
  await command;
  assert.equal(calls.filter(call=>call[0]==='/api/memory/clear').length,0,boundary+' boundary must invalidate pending slash dispatch');
}
calls.length=0;
context.respond=path=>path==='/api/slash/parse'?{kind:'dispatch',dispatch:true,canonical:'/memory clear'}:{count:0};
await context.runSlashMaybeFuzzy('/memory clear');
assert.equal(calls.filter(call=>call[0]==='/api/memory/clear').length,1,'unchanged context still dispatches an exact command');
console.log('pending slash responses respect session and review boundaries');
