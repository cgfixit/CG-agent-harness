// Exercise the shipped /loop turn prompt, GOAL_DONE marker and stall checks.
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
const html = readFileSync(new URL('../assets/static/harness.html', import.meta.url), 'utf8');
const start = html.indexOf('/* ── chat ── */');
const end = html.indexOf('function sleepMs(', start);
assert.ok(start !== -1 && end > start, 'loop helpers are present in the console');
const ctx = vm.createContext({});
vm.runInContext(html.slice(start, end) + ';this.api={replyHasGoalDone,loopTurnPrompt,repliesNearlyRepeat,loopBlockingWebCode,loopGoalFromMessages,loopGoalFromSession};', ctx);
const {replyHasGoalDone, loopTurnPrompt, repliesNearlyRepeat, loopBlockingWebCode, loopGoalFromMessages, loopGoalFromSession} = ctx.api;

for (const done of ['GOAL_DONE', '**GOAL_DONE**', '`GOAL_DONE`', '## GOAL_DONE', 'GOAL_DONE.', '> GOAL_DONE',
  '- GOAL_DONE', '__GOAL_DONE__', 'Summary.\r\n**GOAL_DONE**\r\n   \r\n', '1. GOAL_DONE', '3) **GOAL_DONE**']) {
  assert.equal(replyHasGoalDone(done), true, JSON.stringify(done));
}
for (const notDone of ['', 'I will write GOAL_DONE when finished.', '1. Write GOAL_DONE at the end.', '2024 GOAL_DONE', 'GOAL_DONE_LATER', 'NOT GOAL_DONE', 'goal_done', 'The page quoted a marker.\n> GOAL_DONE.\nThe investigation continues.', null]) {
  assert.equal(replyHasGoalDone(notDone), false, JSON.stringify(notDone));
}

const prompt = loopTurnPrompt(2, 3, 'Write   a\nparser');
assert.ok(prompt.startsWith('Loop turn 2 of 3. Session goal: Write a parser\n'), prompt);
assert.ok(prompt.includes('Complete only harness turn 2; tool calls and evidence digests do not advance the turn.'));
assert.ok(prompt.includes('GOAL_DONE on its own line') && !/27b/i.test(prompt), 'model-agnostic marker instruction');
const fullGoal = 'x'.repeat(1930) + ' FINAL_CONSTRAINT: do not search the web; CHECKED_441';
assert.ok(loopTurnPrompt(1, 1, fullGoal).includes(fullGoal), 'late constraints in every valid goal reach the latest user turn');
const long = loopTurnPrompt(1, 1, 'x'.repeat(2001));
assert.ok(long.includes('x'.repeat(1999) + '…') && !long.includes('x'.repeat(2000)), 'goal reminder is bounded by the server goal limit');
const astral = loopTurnPrompt(1, 1, 'x'.repeat(1998) + '😀😀 tail');
assert.ok(astral.includes('x'.repeat(1998) + '😀…'), astral);
assert.ok(!/[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/.test(astral), 'no lone surrogate reaches JSON');

const answer = 'The parser reads tokens from the lexer, builds an AST for each statement, and reports the first syntax error with its line number and column.';
assert.equal(repliesNearlyRepeat(answer, answer), true);
assert.equal(repliesNearlyRepeat(answer, '**' + answer.toUpperCase() + '**'), true, 'formatting and case are not progress');
assert.equal(repliesNearlyRepeat(answer, answer.replace('first syntax error', 'first syntax errors')), true, 'a one-word edit of a long reply is a stall');
assert.equal(repliesNearlyRepeat(answer, 'Next, add error recovery: skip to the next semicolon after a syntax error and keep parsing so later errors are reported too.'), false);
assert.equal(repliesNearlyRepeat('Step 1 done.', 'Step 2 done.'), false, 'short replies compare word for word');
console.log('loop continuation: GOAL_DONE decorations, bounded model-agnostic prompt and near-repeat stall passed');

// Only a refusal that repeats on every turn stops an unattended loop; one read's failure does not.
const page = {tool:'web_fetch', ok:true, result:{url:'https://docs.example/a', text:'x'}};
assert.equal(loopBlockingWebCode([page, {tool:'web_fetch', ok:false, code:'WEB_HOST_DENIED', message:'denied'}]), null, 'one denied URL beside a read');
assert.equal(loopBlockingWebCode([{tool:'web_fetch', ok:false, code:'WEB_DNS', message:'DNS lookup failed'}]), null, 'an unreachable URL with no other read');
assert.equal(loopBlockingWebCode([{tool:'web_fetch', ok:false, code:'WEB_TOKEN_BUDGET', message:'no room left for this result'}, page]), null, 'one result that did not fit');
assert.equal(loopBlockingWebCode([{tool:'web', ok:false, code:'WEB_TOKEN_BUDGET', message:'no room for a tool round'}]), 'WEB_TOKEN_BUDGET', 'a round the budget refused outright');
assert.equal(loopBlockingWebCode([{tool:'web', ok:true, code:'WEB_TOOLS_WITHHELD', message:'final answer reserved'}]), null, 'reserving the answer is not a failure');
assert.equal(loopBlockingWebCode([page, {tool:'web_search', ok:false, code:'WEB_ALLOWLIST_EMPTY', message:'no URL permitted'}]), 'WEB_ALLOWLIST_EMPTY');
assert.equal(loopBlockingWebCode([{tool:'web_search', ok:false, code:'WEB_GOOGLE_PERMISSION', message:'search needs a key'}]), 'WEB_GOOGLE_PERMISSION');
assert.equal(loopBlockingWebCode([]), null); assert.equal(loopBlockingWebCode(null), null);
console.log('Loop web-tool stop policy: per-read failures continue, repeating refusals stop.');

// Exercise asynchronous session ownership in the shipped loop runner.
const source=html.slice(html.indexOf('async function runLoopTurns()'),html.indexOf('function requestLoopStop('));
function fixture() {
 let resolve, reject, started; const reached=new Promise(a=>{started=a;}); const upload=new Promise((a,b)=>{resolve=a;reject=b;});
 const ctx=vm.createContext({crypto,MAX_LOOP_FAILURES:2,loopState:{remaining:1,total:1},currentSession:'old',sessionRevision:1,sessionGoal:'old goal',paintGoalLoop(){},api:async()=>({goal:'old goal'}),loopTurnPrompt:()=>'',inflightSearch:null,inflightChat:null,retryAttachmentIds:null,attachInput:{files:['file']},sendBtn:{disabled:false},uploadChatAttachments:()=>{started();return upload;},releaseSendGate(){ctx.releases++;},releases:0,showError(){ctx.errors++;},errors:0,stopLoop(){ctx.loopState=null;},paintAttach(){},sendChat:async()=>'',sleepMs:async()=>{}});
 vm.runInContext(source,ctx);
 return {ctx,resolve,reject,reached};
}
for(const fail of [false,true]){
 const {ctx,resolve,reject,reached}=fixture();
 const pending=ctx.runLoopTurns();
 await reached;
 const fresh={remaining:2,total:2};ctx.loopState=fresh;ctx.currentSession='new';ctx.sessionRevision=2;ctx.retryAttachmentIds={session:'new',ids:['new-file']};
 if(fail) reject(Error('old upload failed'));else resolve(['old-file']);
 await pending;
 assert.equal(ctx.loopState,fresh);assert.equal(ctx.retryAttachmentIds.ids[0],'new-file');assert.equal(ctx.releases,0);assert.equal(ctx.errors,0);
}
console.log('Old loop upload success/failure preserves the new session and loop.');

// A turn that fails without a verdict (timeout, truncated reply, network error) is retried by an
// unattended loop up to MAX_LOOP_FAILURES; an attended loop hands the retry to the operator; a
// refusal that already stopped the loop inside sendChat is never retried.
function retryFixture(auto, sendChat) {
 const box={crypto,MAX_LOOP_FAILURES:2,LOOP_COOLDOWN_MS:0,MAX_LOOP_TOTAL_COMPLETION_TOKENS:12000,WEB_TOOL_NEXT_STEP:{},loopState:{remaining:1,total:1,auto,failures:0,completionTokens:0,lastReply:''},currentSession:'s',sessionRevision:1,sessionGoal:'goal',paintGoalLoop(){},api:async()=>({goal:'goal'}),loopTurnPrompt:()=>'turn',inflightSearch:null,inflightChat:null,retryAttachmentIds:null,attachInput:{files:[]},sendBtn:{disabled:false},releaseSendGate(){},showError(){},paintAttach(){},sends:0,notices:[],stops:[],sleepMs:async()=>{},repliesNearlyRepeat:()=>false,replyHasGoalDone:()=>false};
 box.ids=[];box.sendChat=async(text,asLoop,extra)=>{box.sends++;box.ids.push(extra.loop_id);return sendChat(box);};
 box.sys=m=>{box.notices.push(m);};
 box.stopLoop=r=>{box.stops.push(r);box.loopState=null;};
 const ctx=vm.createContext(box); vm.runInContext(source,ctx); return ctx;
}
{
 // Every turn of one loop, across a manual pause and a retry, names the same id; a new loop names another (#1548).
 const manual=retryFixture(false,box=>box.sends===2?null:'Progress '+box.sends); const loop=manual.loopState; loop.remaining=loop.total=3;
 await manual.runLoopTurns(); await manual.runLoopTurns(); await manual.runLoopTurns();
 assert.equal(manual.sends,3); assert.match(manual.ids[0],/^[0-9a-f]{32}$/); assert.equal(new Set(manual.ids).size,1);
 manual.loopState={remaining:1,total:1,auto:false,failures:0,completionTokens:0,lastReply:''}; await manual.runLoopTurns();
 assert.notEqual(manual.ids[3],manual.ids[0]);
}
{
 const once=retryFixture(true,box=>box.sends===1?null:'Progress on the goal.'); await once.runLoopTurns();
 assert.equal(once.sends,2,'auto retries the failed turn'); assert.ok(once.notices.some(n=>n.includes('retrying this turn')),once.notices.join('|'));
 assert.deepEqual(once.stops,['loop budget exhausted (1 turn(s))']);
 const twice=retryFixture(true,()=>null); await twice.runLoopTurns();
 assert.equal(twice.sends,2,'auto gives up after MAX_LOOP_FAILURES failures'); assert.match(twice.stops[0],/^loop aborted — 2 consecutive chat failures/);
 const attended=retryFixture(false,()=>null); await attended.runLoopTurns();
 assert.equal(attended.sends,1,'an attended loop does not retry by itself'); assert.deepEqual(attended.stops,[]); assert.equal(attended.loopState.failures,1);
 assert.ok(attended.notices.at(-1).includes('/loop to retry'),attended.notices.join('|'));
 const refused=retryFixture(true,box=>{box.stopLoop('loop stopped — WEB_TOOL_DENIED');return null;}); await refused.runLoopTurns();
 assert.equal(refused.sends,1,'a refusal that stopped the loop is not retried'); assert.deepEqual(refused.stops,['loop stopped — WEB_TOOL_DENIED']);
}
console.log('Unattended loop retries a verdict-less turn up to MAX_LOOP_FAILURES; attended and refused loops do not.');

// A browser loop turn refused because the model speed measurement holds the
// model waits for /api/status to report it over, then sends the same turn
// once. The shipped sendChat runs here against a fake clock.
{
 const slice=(from,to)=>{const a=html.indexOf(from),b=html.indexOf(to,a);assert.ok(a!==-1&&b>a,from);return html.slice(a,b);};
 const waitSource=slice('const LOOP_RETRY_CAP_SEC','/* Status/discard')+slice('async function sleepUnlessStopped(','function stopLoop(')+slice('async function sendChat(','const ATTACHMENT_UPLOAD_TIMEOUT_MS')+slice('function errorCopy(','const user  =')+';this.limits={cap:LOOP_RETRY_CAP_SEC,poll:MODEL_TUNE_POLL_MS,owner:MODEL_TUNE_OWNER};';
 const refusal=(code,details,retryAfter)=>Object.assign(new Error(code),{code,status:code==='CHAT_BUSY'?409:429,details:details||{},retryAfter:retryAfter||0});
 const tuneBusy=()=>refusal('CHAT_BUSY',{busy:'model_tune'});
 // chat(box): what POST /api/chat does on each call; status(box): what GET /api/status answers.
 function waitFixture(auto,chat,status){
  const box={composerRevision:0,clock:0,posts:0,polls:0,notices:[],stops:[],errors:[],refreshes:0,sessionRevision:1,currentSession:'s',inflightChat:null,lastStatus:null,
   loopState:{remaining:1,total:1,auto,stop:false},sendBtn:{disabled:false},stream:{setAttribute(){},removeAttribute(){},scrollTop:0,scrollHeight:0},
   AbortController,awaitStyleWrites:async()=>{},user(){},agent(){},releaseSendGate(){},paintStop(){},followsStream:()=>true,followStream(){},apiRetryDelay:()=>0,modelEndpoint:()=>'',
   finishChat:async r=>r.reply};
  box.input={value:''}; box.setComposer=text=>{box.input.value=text;};
  box.Date={now:()=>box.clock};
  box.elapsed=0;
  box.performance={now:()=>box.elapsed};
  box.sleepMs=async ms=>{box.clock+=ms;box.elapsed+=ms;};
  box.sys=m=>{box.notices.push(m);};
  box.showError=e=>{box.errors.push(e.code);};
  box.refreshStatus=()=>{box.refreshes++;};
  box.stopLoop=r=>{box.stops.push(r);if(box.loopState)box.loopState.stop=true;box.loopState=null;};
  box.statusTimeouts=[];
  box.api=async (path,method,body,timeoutMs)=>{
   if(path==='/api/status'){box.polls++;box.statusTimeouts.push(timeoutMs);return status(box);}
   assert.equal(path,'/api/chat');box.posts++;return chat(box);
  };
  const ctx=vm.createContext(box); vm.runInContext(waitSource,ctx); return ctx;
 }
 const refusedOnce=box=>{if(box.posts===1)throw tuneBusy();return {reply:'turn reply'};};
 const overAfter=n=>box=>({measuring_model_speed:box.polls<n});
 for (const auto of [false,true]) {
  const held=waitFixture(auto,refusedOnce,overAfter(3));
  assert.equal(await held.sendChat('turn',true),'turn reply','the same turn runs once the measurement ends (auto '+auto+')');
  assert.equal(held.posts,2);assert.equal(held.polls,3);assert.deepEqual(held.stops,[]);assert.deepEqual(held.errors,[]);
  assert.equal(held.clock,3*held.limits.poll,'one status read per poll interval');
  assert.ok(held.notices.some(n=>n.includes('being measured')&&n.includes('/loop stop')),held.notices.join('|'));
  assert.equal(held.refreshes,2,'the model chip is repainted when the wait starts and ends');
 }
 const stopped=waitFixture(false,refusedOnce,box=>{if(box.polls===2)box.stopLoop('loop stop honored');return {measuring_model_speed:true};});
 assert.equal(await stopped.sendChat('turn',true),null);assert.equal(stopped.posts,1,'/loop stop during the wait sends nothing more');
 assert.deepEqual(stopped.stops,['loop stop honored']);assert.deepEqual(stopped.errors,[]);
 const restarted=waitFixture(false,refusedOnce,box=>{if(box.polls===1){box.stopLoop('loop stop honored');box.loopState={remaining:1,total:1,auto:false,stop:false};}return {measuring_model_speed:false};});
 assert.equal(await restarted.sendChat('turn',true),null);assert.equal(restarted.posts,1,'a stopped turn does not resume under a newer loop');
 const switched=waitFixture(false,refusedOnce,box=>{box.sessionRevision++;return {measuring_model_speed:false};});
 assert.equal(await switched.sendChat('turn',true),null);assert.equal(switched.posts,1,'a session change during the wait drops the turn');
 assert.deepEqual(switched.stops,[]);assert.deepEqual(switched.errors,[]);
 const never=waitFixture(false,refusedOnce,()=>({measuring_model_speed:true}));
 assert.equal(await never.sendChat('turn',true),null);assert.equal(never.posts,1,'the cap ends the wait without another send');
 assert.equal(never.clock,never.limits.cap*1000);assert.equal(never.polls,never.limits.cap*1000/never.limits.poll-1,'no status read at the deadline itself');
 assert.deepEqual(never.errors,['CHAT_BUSY']);assert.match(never.stops[0],/^loop stopped — the model speed measurement was still running after 300 s/);
 // The deadline holds after every await (#1211): a status read that answers
 // ready after the cap, or a timer that fires after the tab slept past it,
 // expires the turn instead of resending it.
 const capMs=never.limits.cap*1000;
 const lateRead=waitFixture(false,refusedOnce,box=>{if(box.clock+box.limits.poll<capMs)return {measuring_model_speed:true};box.clock+=10000;return {measuring_model_speed:false};});
 assert.equal(await lateRead.sendChat('turn',true),null);assert.equal(lateRead.posts,1,'a ready status that arrives after the cap sends nothing');
 assert.deepEqual(lateRead.errors,['CHAT_BUSY']);assert.match(lateRead.stops[0],/^loop stopped — the model speed measurement was still running after 300 s/);
 assert.ok(lateRead.statusTimeouts.every(t=>t>=1&&t<=15000),'each status read is bounded: '+lateRead.statusTimeouts.join(','));
 const slept=waitFixture(false,refusedOnce,()=>({measuring_model_speed:false}));
 let jumped=false;slept.sleepMs=async ms=>{slept.clock+=ms;if(!jumped){jumped=true;slept.clock+=3600*1000;}};
 assert.equal(await slept.sendChat('turn',true),null);assert.equal(slept.posts,1,'a timer resuming an hour late sends nothing');
 assert.equal(slept.polls,0,'no status read after the deadline');assert.match(slept.stops[0],/^loop stopped — the model speed measurement/);
 const nearCap=waitFixture(false,refusedOnce,box=>({measuring_model_speed:box.clock<capMs-box.limits.poll}));
 assert.equal(await nearCap.sendChat('turn',true),'turn reply','a release inside the window still sends exactly once');
 assert.equal(nearCap.posts,2);assert.deepEqual(nearCap.stops,[]);
 assert.ok(nearCap.statusTimeouts.at(-1)<=nearCap.limits.poll,'the last read is bounded by the time left: '+nearCap.statusTimeouts.at(-1));
 const flaky=waitFixture(false,refusedOnce,box=>{if(box.polls===1)throw refusal('RATE_LIMIT');return {measuring_model_speed:false};});
 assert.equal(await flaky.sendChat('turn',true),'turn reply','a failed status read is asked again');assert.equal(flaky.polls,2);
 // An auditor's status reply carries no measurement field: one delayed resend, then the ordinary stop.
 const blind=waitFixture(false,()=>{throw tuneBusy();},()=>({}));
 assert.equal(await blind.sendChat('turn',true),null);assert.equal(blind.posts,2,'never more than one resend per turn');
 assert.deepEqual(blind.stops,['loop stopped — CHAT_BUSY']);
 // A stream error may carry no details at all.
 for (const details of [{cancel:'/api/chat/cancel'},{busy:'loop_run'},undefined]) {
  const other=waitFixture(true,()=>{throw Object.assign(refusal('CHAT_BUSY'),{details});},()=>({}));
  assert.equal(await other.sendChat('turn',true),null);assert.equal(other.posts,1,'another owner is not waited out');assert.equal(other.polls,0);
  assert.deepEqual(other.stops,['loop stopped — CHAT_BUSY']);
 }
 const ordinary=waitFixture(false,()=>{throw tuneBusy();},()=>({}));
 assert.equal(await ordinary.sendChat('hello',false),null);assert.equal(ordinary.posts,1,'ordinary chat still refuses busy at once');
 assert.equal(ordinary.input.value,'hello','recover the refused chat for editing');
 const edited=waitFixture(false,box=>{box.composerRevision++;throw tuneBusy();},()=>({}));
 await edited.sendChat('refused',false);
 assert.equal(edited.input.value,'','a late refusal must not undo a newer edit, even an empty one');
 assert.equal(ordinary.polls,0);assert.deepEqual(ordinary.stops,[]);assert.deepEqual(ordinary.errors,['CHAT_BUSY']);assert.ok(ordinary.loopState);
 // The rate-limit wait keeps its rule: unattended loops wait, attended loops stop.
 const rateLimitedOnce = (code, wait) => box => {
  if (box.posts === 1) throw refusal(code, {}, wait);
  return {reply:'after the window'};
 };
 const rated = waitFixture(true, rateLimitedOnce('LOOP_RATE_LIMIT', 2), () => ({}));
 assert.equal(await rated.sendChat('turn', true), 'after the window');
 assert.equal(rated.clock, 2000);
 assert.equal(rated.posts, 2);
 assert.equal(rated.polls, 0);
 const atCap = waitFixture(true, rateLimitedOnce('LOOP_RATE_LIMIT', rated.limits.cap), () => ({}));
 assert.equal(await atCap.sendChat('turn', true), 'after the window', 'exactly the advertised maximum is eligible');
 assert.equal(atCap.posts, 2);
 // The wait sleeps in slices that absorb earlier lateness, so only the slice
 // that ends it (refused at clock 0) can carry the wake past the deadline.
 const lastSliceLate = (box, lateMs) => async ms => {
  const extra = box.clock + ms >= box.limits.cap * 1000 ? lateMs : 0;
  box.clock += ms + extra;
  box.elapsed += ms + extra;
 };
 // Real timers fire late: a few ms, or up to a minute in a hidden tab
 // (Chrome aligns its timers to one wake-up a minute). The advertised maximum
 // still retries; a wake later than that grace still stops.
 for (const lateMs of [4, 59 * 1000]) {
  const jittered = waitFixture(true, rateLimitedOnce('LOOP_RATE_LIMIT', rated.limits.cap), () => ({}));
  jittered.sleepMs = lastSliceLate(jittered, lateMs);
  assert.equal(await jittered.sendChat('turn', true), 'after the window', 'a ' + lateMs + ' ms late timer at the maximum wait retries');
  assert.equal(jittered.posts, 2);
  assert.deepEqual(jittered.stops, []);
 }
 const pastGrace = waitFixture(true, rateLimitedOnce('LOOP_RATE_LIMIT', rated.limits.cap), () => ({}));
 pastGrace.sleepMs = lastSliceLate(pastGrace, 61 * 1000);
 assert.equal(await pastGrace.sendChat('turn', true), null, 'a wake past the grace sends nothing');
 assert.equal(pastGrace.posts, 1);
 assert.match(pastGrace.stops[0], /rate-limit retry window expired/);
 for (const code of ['LOOP_RATE_LIMIT', 'RATE_LIMIT']) {
  const late = waitFixture(true, rateLimitedOnce(code, 2), () => ({}));
  late.sleepMs = async ms => { late.clock += ms + 3600 * 1000; };
  assert.equal(await late.sendChat('turn', true), null, 'the expired turn ends without a reply');
  assert.equal(late.posts, 1, 'an expired rate-limit wait sends no retry');
  assert.deepEqual(late.errors, [code]);
  assert.match(late.stops[0], /rate-limit retry window expired/);
 }
 const clockRollback = waitFixture(true, rateLimitedOnce('LOOP_RATE_LIMIT', 2), () => ({}));
 clockRollback.sleepMs = async ms => {
  clockRollback.clock += ms;
  clockRollback.elapsed += ms + 3600 * 1000;
 };
 assert.equal(await clockRollback.sendChat('turn', true), null, 'wall-clock rollback cannot extend the elapsed cap');
 assert.equal(clockRollback.posts, 1);
 const attendedRate=waitFixture(false,()=>{throw refusal('LOOP_RATE_LIMIT',{},2);},()=>({}));
 assert.equal(await attendedRate.sendChat('turn',true),null);assert.equal(attendedRate.posts,1);assert.deepEqual(attendedRate.stops,['loop stopped — LOOP_RATE_LIMIT']);
 const copy=held=>held.errorCopy;
 const errorCopy=copy(waitFixture(false,refusedOnce,overAfter(1)));
 assert.equal(errorCopy(tuneBusy(),'CHAT_BUSY: busy').title,"The model's speed is being measured");
 assert.ok(!/loop stop/.test(errorCopy(tuneBusy(),'CHAT_BUSY: busy').action),'a measurement has no turn to abort');
 assert.equal(errorCopy(refusal('CHAT_BUSY',{cancel:'/api/chat/cancel'}),'CHAT_BUSY: busy').title,'A reply is still being generated');
}
console.log('A loop turn refused for the model speed measurement waits, within the cap, and is sent once more; stop, session change and other owners end it.');

// Execute the actual slash branch too: preflight must use its own session guard.
const loopCase=html.slice(html.indexOf("      case 'loop': {"),html.indexOf("      case 'tokens': {"));
const loopConfigSrc=html.slice(html.indexOf('function applyLoopConfig('),html.indexOf('/* A turn that needed compaction'));
/* Run the shipped /loop branch; fixtures that do not care get inert auto-start helpers. */
function runLoopCase(c){
  vm.runInContext(html.slice(html.indexOf('const LOOP_UNBOUNDED_WARNING ='),html.indexOf('/* The server-side /loop runner')),c);
  vm.runInContext(loopConfigSrc,c);
  const setter=html.indexOf('function setCurrentSession(');
  vm.runInContext(html.slice(setter,html.indexOf('let promptHistory =',setter)),c);
  for(const [k,v] of Object.entries({MAX_GOAL_CHARS:2000,DEFAULT_LOOP_TURNS:3,lastStatus:null,AUTO_LOOP_START_MS:5000,cancelAutoLoopStart(){},resetNotesDialog(){},goalWebNote:()=>'',refreshSessions:async()=>{},
    scheduleAutoLoopStart(line,lead){(c.scheduled||(c.scheduled=[])).push(line);}})) if(!(k in c)) c[k]=v;
  return vm.runInContext('(async()=>{switch("loop"){'+loopCase+'}})()',c);
}
const command=vm.createContext({rest:['2'],loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,api:async(path)=>path==='/api/status'?{provider:'ollama',chat_tools_available:true}:{goal:'stored goal',live_attachment_pins:1},paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{command.ran=true;}});
await runLoopCase(command);
assert.equal(command.ran,true);
assert.equal(command.sessionGoal,'stored goal');
assert.equal(command.loopState.remaining,2);
console.log('Loop command preflight loads goal and starts the owned loop.');

for (const server of [false, true]) {
  for (const unbounded of [true, false]) {
    const notes=[];
    const c=vm.createContext({rest:['2'],loopState:null,loopAuto:server,serverLoopSupported:server,MAX_LOOP_TURNS:unbounded?0:50,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,
      api:async path=>path==='/api/status'?{provider:'ollama',loop:{unbounded}}:{goal:'stored goal'},
      paintGoalLoop(){},sys:line=>notes.push(line),ran:'',runLoopTurns:async()=>{c.ran='browser';},runServerLoop:async()=>{c.ran='server';}});
    await runLoopCase(c);
    assert.equal(c.ran,server?'server':'browser','a warning never blocks either loop path');
    assert.equal(notes.filter(line=>line.startsWith('Warning: configured /loop budgets are unlimited')).length,unbounded?1:0);
  }
}
console.log('Both loop paths warn only for server-reported unbounded budgets and still run.');

// A bare manual /loop keeps the short default; /loop auto (the server path)
// runs to the configured cap, and to the default only when the cap is unlimited.
for (const server of [false, true]) {
  for (const [cap, manual, auto] of [[0, 3, 3], [1, 1, 1], [2, 2, 2], [50, 3, 50]]) {
    const turns = server ? auto : manual;
    const c=vm.createContext({rest:[],loopState:null,loopAuto:server,serverLoopSupported:server,MAX_LOOP_TURNS:0,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,
      api:async path=>path==='/api/status'?{provider:'ollama',loop:{max_turns:cap}}:{goal:'stored goal'},
      paintGoalLoop(){},sys(){},runLoopTurns:async()=>{},runServerLoop:async()=>{}});
    await runLoopCase(c);
    assert.equal(c.loopState.total,turns,`bare /loop with a turn cap of ${cap}`);
    assert.equal(c.loopState.server,server);
  }
}
console.log('Bare /loop limits default turns using preflight, even before a status refresh; /loop auto runs to the cap.');

// Goal derivation: the last own prompt, never a loop turn or compaction note.
assert.equal(loopGoalFromMessages([{role:'user',content:'first'},{role:'assistant',content:'ack'},{role:'user',content:'fix the parser'}],2000),'fix the parser');
assert.equal(loopGoalFromMessages([{role:'user',content:'Loop turn 1 of 3. Session goal: x'},{role:'user',content:'[session-compacted]\nsummary'}],2000),'','loop turns and compaction notes are not goals');
assert.equal(loopGoalFromMessages([{role:'user',content:'  '},{role:'assistant',content:null}],2000),'');
assert.equal(loopGoalFromMessages(null,2000),'');
assert.equal(loopGoalFromMessages([{role:'user',content:'x'.repeat(3000)}],2000).length,2000,'bounded by the server goal limit');
assert.equal(loopGoalFromMessages(['older ask','/loop stop','/goal clear'],2000),'older ask','prompt-history strings work; slash commands are not goals');
assert.equal(loopGoalFromSession({prompt_history:['first','timed-out ask','/loop'],messages:[{role:'user',content:'first'}]},2000),'timed-out ask','a failed prompt in the history outranks the last successful message');
assert.equal(loopGoalFromSession({prompt_history:['/help'],messages:[{role:'user',content:'legacy'}]},2000),'legacy','history of only commands falls back to messages');
assert.equal(loopGoalFromSession(null,2000),'');
console.log('Loop goal derivation takes the last own prompt and stays bounded.');

// A goal-less /loop derives the goal from the session and starts; with no
// prompt history at all it is still refused.
{
  const calls=[];
  const derive=vm.createContext({rest:['2'],loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,MAX_GOAL_CHARS:2000,loopGoalFromSession,
    api:async(path,method,body)=>{calls.push({path,method,body});
      if(path==='/api/status')return{provider:'ollama',chat_tools_available:true};
      if(method==='POST')return{goal:body.goal,goal_web_mode:'all'};
      return {goal:'',messages:[{role:'user',content:'Loop turn 1 of 3. Session goal: x'},{role:'assistant',content:'ack'},{role:'user',content:'fix the parser'}],live_attachment_pins:0};},
    paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{derive.ran=true;}});
  await runLoopCase(derive);
  const set=calls.find(c=>c.method==='POST');
  assert.equal(set.path,'/api/sessions/owned/goal');
  assert.equal(set.body.goal,'fix the parser','the last own prompt becomes the goal');
  assert.equal(derive.ran,true);
  const bare=vm.createContext({rest:['2'],loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,MAX_GOAL_CHARS:2000,loopGoalFromSession,
    api:async(path)=>path==='/api/status'?{provider:'ollama',chat_tools_available:true}:{goal:'',messages:[],live_attachment_pins:0},
    paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{bare.ran=true;}});
  await runLoopCase(bare);
  assert.equal(bare.ran,false,'no goal and no prompt history never starts a loop');
  const cloudCalls=[];
  const cloud=vm.createContext({rest:['--web','fetch'],loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,MAX_GOAL_CHARS:2000,loopGoalFromSession,
    api:async(path,method,body)=>{cloudCalls.push({path,method,body});
      if(path==='/api/status')return{provider:'grok',base_url:null};
      if(method==='POST')return{goal:body.goal,goal_web_mode:body.web_mode||'all'};
      return {goal:'',messages:[{role:'user',content:'fix the parser'}],live_attachment_pins:0};},
    paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{cloud.ran=true;}});
  await runLoopCase(cloud);
  assert.equal(cloud.ran,false,'cloud /loop is refused');
  assert.equal(cloudCalls.some(c=>c.method==='POST'),false,'a refused cloud /loop persists neither a derived goal nor a web mode');
  function loopFixture(rest,extra){
    const box=Object.assign({rest,loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,MAX_GOAL_CHARS:2000,loopGoalFromSession,
      calls:[],paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{box.ran=true;},
      api:async(path,method,body)=>{box.calls.push({path,method,body});if(box.during)box.during(path,method);
        if(path==='/api/status')return{provider:'ollama',chat_tools_available:true};
        if(method==='POST')return{goal:body.goal,goal_web_mode:body.web_mode||'all'};
        return {goal:'',messages:[{role:'user',content:'fix the parser'}],live_attachment_pins:0};}},extra||{});
    return vm.createContext(box);
  }
  const run=runLoopCase;
  const invalid=loopFixture(['--nope']); await run(invalid);
  assert.equal(invalid.calls.length,0,'an invalid flag persists nothing');
  assert.equal(invalid.ran,false);
  const zero=loopFixture(['0']); await run(zero);
  assert.equal(zero.calls.length,0,'/loop 0 persists nothing');
  const atomic=loopFixture(['--web','fetch','2']); await run(atomic);
  const posts=atomic.calls.filter(c=>c.method==='POST');
  assert.equal(posts.length,1,'the derived goal and the requested mode land in one write');
  assert.equal(JSON.stringify(posts[0].body),JSON.stringify({goal:'fix the parser',web_mode:'fetch'}));
  assert.equal(atomic.ran,true);
  const finite={provider:'ollama',loop:{max_turns:1,max_total_completion_tokens:100,unbounded:false}};
  const unlimited={provider:'ollama',loop:{max_turns:0,max_total_completion_tokens:0,unbounded:true}};
  for (const [before, after, turns] of [[unlimited, finite, 1], [finite, unlimited, 2]]) {
    const notices=[];
    const reloaded=loopFixture(['2'],{sys:line=>notices.push(line),api:async(path,method,body)=>{
      if(path==='/api/status')return before;
      if(method==='POST'){
        // A status refresh applies the new limits while the goal write is in flight.
        reloaded.lastStatus=after;
        reloaded.applyLoopConfig(after);
        return {goal:body.goal};
      }
      return {goal:'',prompt_history:['fix the parser']};
    }});
    await run(reloaded);
    assert.equal(reloaded.loopState.remaining,turns,'preflight uses the refreshed turn cap');
    assert.equal(notices.some(line=>line.startsWith('Warning: configured /loop budgets are unlimited')),after.loop.unbounded,'preflight warns according to the refreshed limits');
  }
  const stoppedSlash=loopFixture(['2']);
  stoppedSlash.during=(path,method)=>{if(method==='POST')stoppedSlash.loopCancelGeneration++;};
  await run(stoppedSlash);
  assert.equal(stoppedSlash.ran,false,'/loop stop during the goal seed cancels the explicit /loop');
  assert.equal(stoppedSlash.loopState,null);
  console.log('Goal-less /loop validates first, seeds goal and mode atomically, and honors a stop during setup.');
  console.log('Goal-less /loop derives the goal from the last prompt; empty history stays refused.');
}

// Context-pressure default: maybeAutoLoop continues a compacted turn toward
// the goal, derives a missing goal, and stays off for cloud or running loops.
{
  const autoSrc=html.slice(html.indexOf('async function maybeAutoLoop()'),html.indexOf('window.addEventListener',html.indexOf('async function maybeAutoLoop()')));
  function autoFixture(provider,goal,messages){
    const box={loopState:null,currentSession:'s',sessionRevision:0,loopCancelGeneration:0,sessionGoal:goal,lastStatus:{provider,base_url:provider==='ollama'?'http://127.0.0.1:11434':null},
      MAX_GOAL_CHARS:2000,DEFAULT_LOOP_TURNS:3,MAX_LOOP_TURNS:1,loopGoalFromSession,calls:[],
      api:async(path,method,body)=>{box.calls.push({path,method,body});if(box.during)box.during(path,method);return method==='POST'?{goal:body.goal}:{goal,messages};},
      paintGoalLoop(){},sys:m=>box.calls.push({sys:m}),showError:e=>{throw e;},runLoopTurns:async()=>{box.looped=true;}};
    const c=vm.createContext(box);vm.runInContext(loopConfigSrc+autoSrc,c);return c;
  }
  const local=autoFixture('ollama','',['fix the parser'].map(content=>({role:'user',content})));
  await local.maybeAutoLoop();
  assert.equal(local.looped,true,'compacted local turn auto-continues');
  assert.equal(local.loopState.auto,true);
  assert.equal(local.loopState.total,1,'compaction continuation respects the turn cap');
  assert.equal(local.calls.find(c=>c.method==='POST').body.goal,'fix the parser');
  assert.equal(local.loopState.autoStarted,true,'an automatic loop is marked so staged attachments stay staged');
  const otherTab=autoFixture('ollama','',[]);
  otherTab.api=async(path,method,body)=>{otherTab.calls.push({path,method,body});return method==='POST'?{goal:body.goal}:{goal:'goal from another tab',messages:[{role:'user',content:'stale prompt'}]};};
  await otherTab.maybeAutoLoop();
  assert.equal(otherTab.looped,true);
  assert.equal(otherTab.sessionGoal,'goal from another tab','a goal stored elsewhere is kept, not overwritten');
  assert.equal(otherTab.calls.some(c=>c.method==='POST'),false);
  const cloud=autoFixture('grok','goal',[]);
  await cloud.maybeAutoLoop();
  assert.equal(cloud.looped,undefined,'cloud never auto-loops');
  const running=autoFixture('ollama','goal',[]);
  running.loopState={running:true};
  await running.maybeAutoLoop();
  assert.equal(running.looped,undefined,'a running loop is left alone');
  const goalless=autoFixture('ollama','',[]);
  await goalless.maybeAutoLoop();
  assert.equal(goalless.looped,undefined,'nothing to continue stays idle');
  const switched=autoFixture('ollama','',[{role:'user',content:'fix the parser'}]);
  switched.during=(path,method)=>{if(method!=='POST'){switched.currentSession='other';switched.sessionRevision++;}};
  await switched.maybeAutoLoop();
  assert.equal(switched.looped,undefined,'a session switch during setup wins');
  assert.equal(switched.calls.some(c=>c.method==='POST'),false,'the old prompt is never written to the new session');
  const stopped=autoFixture('ollama','',[{role:'user',content:'fix the parser'}]);
  stopped.during=(path,method)=>{if(method==='POST')stopped.loopCancelGeneration++;};
  await stopped.maybeAutoLoop();
  assert.equal(stopped.looped,undefined,'/loop stop during setup cancels the continuation');
  assert.equal(stopped.loopState,null);
  // /loop auto during a compaction-started loop turns it off on the first toggle.
  const toggle=vm.createContext({rest:['auto'],loopState:{auto:true,running:true,remaining:2},loopAuto:false,sys(){},paintGoalLoop(){}});
  await runLoopCase(toggle);
  assert.equal(toggle.loopState.auto,false,'one /loop auto stops automatic continuation of an auto-started loop');
  assert.equal(toggle.loopAuto,false);
  console.log('Auto-loop on compaction: local only, goal-derived, never overlaps.');
}

// Execute goal option parsing, persisted payload and invalid-mode refusal.
const goalCase=html.slice(html.indexOf("      case 'goal': {"),html.indexOf("      case 'loop': {"));
for (const [arg, mode, goal] of [['--web off use attachment only','off','use attachment only'],['--web fetch read supplied URL','fetch','read supplied URL'],['ordinary goal',undefined,'ordinary goal'],['--web all '+ '界'.repeat(2000),'all','界'.repeat(2000)],['--web nope test',null,null]]) {
  const calls=[];
  const command=vm.createContext({arg,rest:arg.split(/\s+/),loopAuto:false,loopState:null,currentSession:'owned',sessionGoal:'',MAX_GOAL_CHARS:2000,goalWebNote:()=>'',adoptPendingHistory(){},staleReview:()=>false,api:async(path,method,body)=>{calls.push({path,body});return {goal:body.goal,goal_web_mode:body.web_mode};},paintGoalLoop(){},sys(){},refreshSessions:async()=>{}});
  await vm.runInContext('(async()=>{switch("goal"){'+goalCase+'}})()',command);
  if(mode===null) assert.equal(calls.length,0); else {assert.equal(calls[0].body.web_mode,mode);assert.equal(calls[0].body.goal,goal);}
}
{
  const scheduled=[];
  const auto=vm.createContext({arg:'compare vendors',rest:['compare','vendors'],loopAuto:true,loopState:null,currentSession:'owned',sessionGoal:'',MAX_GOAL_CHARS:2000,goalWebNote:()=>'',adoptPendingHistory(){},staleReview:()=>false,
    api:async(path,method,body)=>({goal:body.goal,goal_web_mode:'all'}),paintGoalLoop(){},sys(){},refreshSessions:async()=>{},scheduleAutoLoopStart:line=>scheduled.push(line)});
  await vm.runInContext('(async()=>{switch("goal"){'+goalCase+'}})()',auto);
  assert.deepEqual(scheduled,['/loop'],'/goal with loop auto on starts the loop after the countdown');
}
console.log('Goal command persists explicit web modes, omits the mode otherwise, and keeps the Unicode goal limit.');

// /loop --web <mode> re-sets the stored goal with that mode before the first turn.
{
  const calls=[];
  const command=vm.createContext({rest:['--web','all','2'],loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,api:async(path,method,body)=>{calls.push({path,method,body});return path==='/api/status'?{provider:'ollama',chat_tools_available:true}:method==='POST'?{goal:body.goal,goal_web_mode:body.web_mode}:{goal:'stored goal',goal_web_mode:'fetch',live_attachment_pins:0};},paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{command.ran=true;}});
  await runLoopCase(command);
  const set=calls.find(c=>c.method==='POST');
  assert.equal(set.path,'/api/sessions/owned/goal');
  assert.equal(set.body.goal,'stored goal');
  assert.equal(set.body.web_mode,'all');
  assert.equal(command.ran,true);
  assert.equal(command.loopState.remaining,2);
  const bad=vm.createContext({rest:['--web','nope'],loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,api:async()=>{throw Error('no request on a bad mode');},paintGoalLoop(){},sys(){},MAX_LOOP_TURNS:8,ran:false,runLoopTurns:async()=>{bad.ran=true;}});
  await runLoopCase(bad);
  assert.equal(bad.ran,false);
  console.log('Loop --web persists the mode on the goal and refuses unknown modes.');
}

// One command sets the goal and loops; auto waits AUTO_LOOP_START_MS before starting.
{
  function fixture(rest,extra){
    const box=Object.assign({rest,loopState:null,loopAuto:false,currentSession:'owned',sessionGoal:'',staleReview:()=>false,loopCancelGeneration:0,loopGoalFromSession,
      calls:[],notes:[],paintGoalLoop(){},sys:m=>box.notes.push(m),MAX_LOOP_TURNS:5,ran:false,runLoopTurns:async()=>{box.ran=true;},
      api:async(path,method,body)=>{box.calls.push({path,method,body});
        if(path==='/api/status')return{provider:'ollama',chat_tools_available:true};
        if(method==='POST')return{goal:body.goal,goal_web_mode:body.web_mode||'all'};
        return {goal:box.calls.filter(c=>c.method==='POST').map(c=>c.body.goal).pop()||'',messages:[],live_attachment_pins:0};}},extra||{});
    return vm.createContext(box);
  }
  const combined=fixture(['--web','fetch','3','compare','hvac','vendors']); await runLoopCase(combined);
  const posts=combined.calls.filter(c=>c.method==='POST');
  assert.equal(posts.length,1,'goal text and web mode land in one write');
  assert.equal(JSON.stringify(posts[0].body),JSON.stringify({goal:'compare hvac vendors',web_mode:'fetch'}));
  assert.ok(combined.calls.findIndex(c=>c.path==='/api/status')<combined.calls.findIndex(c=>c.method==='POST'),'eligibility before the goal is stored');
  assert.equal(combined.ran,true); assert.equal(combined.loopState.remaining,3); assert.equal(combined.sessionGoal,'compare hvac vendors');
  const fresh=fixture(['find','hvac'],{currentSession:null,adoptPendingHistory(){},paintSessionTokens(){},paintStyle(){},$:()=>({}),
    api:async(path,method,body)=>{fresh.calls.push({path,method,body});
      if(path==='/api/status')return{provider:'ollama'};
      if(path==='/api/sessions')return{session_id:'new',tokens:{}};
      if(method==='POST')return{goal:body.goal,goal_web_mode:'all'};
      return {goal:'find hvac',live_attachment_pins:0};}});
  await runLoopCase(fresh);
  assert.equal(fresh.currentSession,'new','a goal with no session creates one'); assert.equal(fresh.ran,true); assert.equal(fresh.loopState.remaining,3);
  const cloud=fixture(['2','find','hvac'],{api:async(path,method,body)=>{cloud.calls.push({path,method,body});return path==='/api/status'?{provider:'grok',base_url:null}:{};}});
  await runLoopCase(cloud);
  assert.equal(cloud.calls.some(c=>c.method==='POST'),false,'a refused cloud /loop stores no goal text'); assert.equal(cloud.ran,false);
  for(const rest of [['3','--help'],['2','4'],['auto','auto'],['auto','2','--web','all','x'],['--web','all','stop'],['--web=all','x']]){
    const bad=fixture(rest); await runLoopCase(bad);
    assert.equal(bad.calls.length,0,rest.join(' ')); assert.equal(bad.ran,false,rest.join(' ')); assert.equal(bad.scheduled,undefined,rest.join(' '));
  }
  const toggle=fixture(['auto']); await runLoopCase(toggle);
  assert.equal(toggle.loopAuto,true); assert.deepEqual(Array.from(toggle.scheduled),['/loop'],'auto on with a session schedules /loop');
  assert.equal(toggle.calls.length,0,'nothing is persisted before the countdown ends');
  const noSession=fixture(['auto'],{currentSession:null}); await runLoopCase(noSession);
  assert.equal(noSession.loopAuto,true); assert.equal(noSession.scheduled,undefined,'nothing to follow yet: no countdown');
  const off=fixture(['auto'],{loopAuto:true,cancelled:0,cancelAutoLoopStart(){off.cancelled++;}}); await runLoopCase(off);
  assert.equal(off.loopAuto,false); assert.equal(off.cancelled,1,'auto off cancels a pending start'); assert.equal(off.scheduled,undefined);
  const withGoal=fixture(['auto','--web','fetch','2','compare','vendors']); await runLoopCase(withGoal);
  assert.equal(withGoal.loopAuto,true,'auto with a goal turns auto on, never off');
  assert.deepEqual(Array.from(withGoal.scheduled),['/loop --web fetch 2 compare vendors']);
  assert.equal(withGoal.calls.length,0,'the goal is stored only when the countdown ends');
  const flagFirst=fixture(['--web','all','auto']); await runLoopCase(flagFirst);
  assert.deepEqual(Array.from(flagFirst.scheduled),['/loop --web all']);
  console.log('/loop sets goal text in one command; /loop auto starts after a countdown and persists nothing before it.');

  // The countdown itself: fires the validated line once, and loses to stop, auto off or a session switch.
  const src=html.slice(html.indexOf('function cancelAutoLoopStart('),html.indexOf('async function runLoopTurns()'));
  function timerBox(){
    const box={timers:[],notes:[],ran:[],autoLoopStart:null,loopAuto:true,loopState:null,currentSession:'s',sessionRevision:0,loopCancelGeneration:0,AUTO_LOOP_START_MS:5000,
      setTimeout(fn,ms){box.timers.push({fn,ms,cleared:false});return box.timers.length-1;},clearTimeout(id){box.timers[id].cleared=true;},
      paintGoalLoop(){},sys:m=>box.notes.push(m),runSlash:line=>{box.ran.push(line);}};
    const c=vm.createContext(box); vm.runInContext(src,c); return c;
  }
  const fire=c=>c.timers.filter(t=>!t.cleared).forEach(t=>t.fn());
  const go=timerBox(); go.scheduleAutoLoopStart('/loop 2 x','loop auto is ON');
  assert.equal(go.timers[0].ms,5000); assert.ok(go.notes[0].includes('starts in 5 s'),go.notes[0]);
  fire(go); assert.deepEqual(Array.from(go.ran),['/loop 2 x']); assert.equal(go.autoLoopStart,null);
  const stop=timerBox(); stop.scheduleAutoLoopStart('/loop','on'); stop.loopCancelGeneration++; fire(stop); assert.equal(stop.ran.length,0,'a stop during the countdown wins');
  const offed=timerBox(); offed.scheduleAutoLoopStart('/loop','on'); offed.cancelAutoLoopStart(''); fire(offed); assert.equal(offed.ran.length,0,'cancel clears the timer');
  const moved=timerBox(); moved.scheduleAutoLoopStart('/loop','on'); moved.currentSession='other'; fire(moved);
  assert.equal(moved.ran.length,0); assert.match(moved.notes.at(-1),/session changed/);
  const again=timerBox(); again.scheduleAutoLoopStart('/loop','on'); again.scheduleAutoLoopStart('/loop 3','on'); fire(again);
  assert.deepEqual(Array.from(again.ran),['/loop 3'],'a newer countdown replaces the older one');
  console.log('Auto-start countdown runs once and yields to stop, auto off, a session switch or a newer countdown.');
}

const notices=[];
const noticeContext=vm.createContext({sys:text=>notices.push(text),renderSearchResults:()=>{throw Error('a budget notice is not a source result');}});
vm.runInContext(html.slice(html.indexOf('function renderChatWebTools('),html.indexOf('function renderWebStatus(')),noticeContext);
noticeContext.renderChatWebTools([{tool:'web',ok:true,code:'WEB_TOOLS_WITHHELD',message:'Final answer reserved.'}]);
assert.equal(notices[0],'web: WEB_TOOLS_WITHHELD — Final answer reserved.');
console.log('Final-answer budget notice renders without inventing a source result.');

// Digest events have no URL and must not pass through the page-link renderer.
const evidenceMessages = [];
const evidenceContext = vm.createContext({
  sys: (...args) => evidenceMessages.push(args), WEB_TOOL_NEXT_STEP: {},
  renderSearchResults: () => { throw new Error('digest rendered as a page'); },
});
vm.runInContext(html.slice(html.indexOf('function renderChatWebTools('), html.indexOf('/* The next step for a refused model web read')), evidenceContext);
vm.runInContext('renderChatWebTools([{tool:"web_evidence",ok:true,result:{supported:[{}],missing:["Limited coverage"]}}])', evidenceContext);
assert.match(evidenceMessages[0][0], /1 cited findings/);
assert.match(evidenceMessages[0][1], /Limited coverage/);
