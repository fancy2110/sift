// Run against the actual TS methods without a WebView or access to real files.
const assert = require('node:assert/strict');
const ts = require('typescript');
const fs = require('node:fs');
const read = path => fs.readFileSync('src/lib/' + path, 'utf8');
const file = ts.createSourceFile('store.ts', read('store.svelte.ts'), ts.ScriptTarget.Latest, true);
const klass = file.statements.find(n => n.name?.text === 'AppStore');
const methods = ['currentNode', 'parentNodeOf', 'MAX_CACHED_TREE_NODES', 'cacheNode', 'touch',
  'dropNode', 'evictCache', 'rememberChildren', 'rebuildCurrentEntries', 'sortedDirectories', 'listEntries',
  'changeAffects', 'noteChanges',
  'handleBatch', 'setProgress', 'scanning', 'syncSubscription', 'adoptSnapshot', 'loadChildren', 'grantPermission', 'handleScanDone', 'startScope', 'switchScope', 'clean', 'matches', 'review', 'canClean', 'canManualClean', 'isManualFinding', 'canReview', 'awaitingVerification', 'partialScan', 'restricted', 'eligible', 'queueable', 'canQueue', 'isProtected'];
const src = `${['changeIndex','changeKey','stripTrailingSlash','parentPathOf'].map(
  m=>file.statements.find(n=>n.name?.text===m).getText(file)).join('\n')}
class Store {
  changes=changeIndex([]);findings=[];selectedIds=new Set();
  progress={}; skippedPaths=[]; permissionRequests=[]; protectedPaths=[]; scopePath='/Synthetic/Large';
  stale=false; changeGap=false; uncertainEpoch=null;
  nodeByPath=new Map();childIds=new Map();settledChildren=new Set();
  scanEpoch=1;currentFiles=[];scanStopWaiters=new Map();generation=1;childSeq=0;
  volumes=[{id:'new',mountPoint:'/'}];refreshCurrentFiles(){} watchCurrentDir(){}
  resetScanState(){this.scanPhase='scanning'}
  snapshotSeq=0;revision=0;observedRevision=0;
  async runAnalysis(){this.analyzed=true}
  ${methods.map(m => klass.members.find(n=>n.name?.text===m).getText(file)).join('\n')}
}
return Store;`;
const compile = s=>ts.transpile(s,{target:ts.ScriptTarget.ES2022});
const {uniqueTargets,receiptMatches,recyclable} = new Function(compile(
  read('review.ts').replace(/import[^;]*;/g,'').replaceAll('export ', '')+'\nreturn {uniqueTargets,receiptMatches,recyclable};'))();
const dir = {path:'/a',isDir:true};
const sibling = {path:'/ab'};
assert.deepEqual(uniqueTargets([dir,{path:'/a/b'},sibling,dir]),[dir,sibling]);
assert(!recyclable({kind:'trash'}));
const ok = {ok:true,cancelled:false,path:'/a',error:null};
assert(receiptMatches([dir],[ok]));
assert(receiptMatches([dir],[{...ok,ok:false,error:'denied'}]));
assert(receiptMatches([dir],[{...ok,ok:false,cancelled:true}]));
assert(receiptMatches([dir],[{...ok,ok:false,cancelled:true,error:'err.cleanupCancelled'}]));
assert(!receiptMatches([dir,sibling],[ok,ok]));
assert(!receiptMatches([dir],[{...ok,cancelled:true}]));
assert(!receiptMatches([dir],[{...ok,error:'boom'}]));
assert(!receiptMatches([dir],[{...ok,ok:false,error:'err.cleanupInterrupted'}]));
for (const error of [null,undefined,'','   ',false]) {
  assert(!receiptMatches([dir],[{...ok,ok:false,error}]));
}
console.log('receipt consistency and cancellation OK');
const deferred = () => Promise.withResolvers();
const calls=[];
const picked=deferred(), starter=deferred();
let grants=0;
const Store = new Function('$state','uniqueTargets','pathIsWithin','parentPathOf','scanChildren','pickDirectory','resolvePermission','startScan','scanSubscription',
  compile(src.replaceAll('AppStore.', 'Store.')))(
  {snapshot:structuredClone},uniqueTargets,(p,root)=>p.startsWith(root),
  p => p==='/' ? null : '/', () => {const r=deferred();calls.push(r);return r.promise},
  ()=>picked.promise,()=>grants++,()=>starter.promise,async()=>({epoch:42,running:false,cancelled:false}));
function rows(n){
  return Array.from({length:n+1},(_,i)=>({id:'i'+i,parentId:i?'i0':null,path:i?'/'+i:'/',isDir:true,size:1,status:'ok',pending:false}));
}
const batch=(discovered,sized=[],epoch=1)=>({epoch,discovered,sized,permissions:[]});
(async()=>{
  for (const n of [255,256,300,1000,2000,4501]) {
    const store=new Store(), all=rows(n);
    for(let i=0;i<all.length;i+=2000)store.handleBatch(batch(all.slice(i,i+2000)));
    assert.equal(store.listEntries.length,n);
    const snapshot = store.listEntries;
    store.scanPhase='scanning';
    store.handleBatch({...batch([]),progress:{files:123,dirs:45}});
    assert.equal(store.scannedFiles,123);
    assert.equal(store.listEntries,snapshot);
    store.handleBatch(batch([],all.slice(1).map((r,i)=>({...r,size:i}))));
    assert.equal(snapshot[0].size,1);
    assert.equal(store.listEntries.length,n);
    assert.equal(store.listEntries[0].size,n-1);
    assert.equal(store.listEntries.at(-1).size,0);
    const largest = all.at(-1);
    store.handleBatch(batch([all[1], all[1]], [{...largest,size:null,status:'denied'}]));
    assert.equal(store.listEntries.length,n);
    assert.equal(store.listEntries[0].size,n-1);
    assert.equal(store.listEntries[0].status,'denied');
    console.log(n,'children OK');
  }
  const lru = new Store();
  lru.handleBatch(batch(rows(0)));
  const dirs = rows(256).slice(1);
  for (const dir of dirs) lru.cacheNode(dir);
  lru.cacheNode(dirs[0]);
  lru.evictCache();
  assert.equal(lru.nodeByPath.size,256);
  assert(lru.nodeByPath.has('/') && lru.nodeByPath.has('/1') && !lru.nodeByPath.has('/2'));
  // Exercise the execution guard independently of disabled UI / cleared IDs.
  const stale = new Store();
  Object.assign(stale,{scanPhase:'completed',analysisPhase:'ready',cleanupMethod:'delete',
    candidates:[{path:'/Synthetic/Large/sample.tmp',size:4096,fingerprint:'1:10'}]});
  const plan = stale.review();
  assert(plan && stale.matches(plan) && plan.purpose === 'formal');
  stale.adoptSnapshot({epoch:2 ** 52 + 1,root:'/Synthetic/Other',running:false});
  assert.equal(stale.scanEpoch,1);
  await stale.clean({...plan,purpose:'preview'},true);
  assert(!stale.cleaning && !stale.receipt);
  const scopedReview = new Store();
  Object.assign(scopedReview, {scanPhase:'completed',analysisPhase:'ready',cleanupMethod:'delete',
    candidates:stale.candidates});
  scopedReview.noteChanges(['/Synthetic/Large/sample.tmp2/logs']);
  assert(scopedReview.review());
  scopedReview.noteChanges(['/Synthetic/Large/sample.tmp']);
  assert(!scopedReview.review());
  assert(scopedReview.changeAffects('/Synthetic/Large/sample.tmp/a'));
  assert(scopedReview.changeAffects('/Synthetic/Large'));
  assert(!scopedReview.changeAffects('/Synthetic/Large/sample.tmp2/cache'));
  for (const change of [{analysisStale:true},{stale:true},{explorerUnverified:true},
    {progress:{denied:1}},{liveScope:{rejected:[],exact:false}},{permissionRequests:[{}]},
    {quickView:'locations'},{scanEpoch:2 ** 52 + 1},{scanEpoch:2},{revision:1},{cleanupMethod:'trash'},{analysisPhase:'error'},
    {candidates:[{...plan.items[0],fingerprint:'1:11'}]}]) {
    const changed = Object.assign(new Store(),stale,change);
    assert(!changed.matches(plan));
    await changed.clean(plan,true);
    assert(!changed.cleaning && !changed.receipt);
  }
  console.log('partial, stale, unverified, changed batch and method blocked');
  // Manual Browse queueing and manual-only review are allowed before/without
  // a clean scan, while automatic findings and rebuilding states stay gated.
  const manual = { path: '/Synthetic/Large/sample.tmp', size: 4096, fingerprint: '1:10',
    source: 'user', kind: 'userMarked', safety: 'review' };
  const auto = { path: '/Synthetic/Large/cache', size: 4096, fingerprint: '1:11',
    source: 'rule:dir.cache', kind: 'cacheDirectory', safety: 'review' };
  const manualStore = (extra = {}) => Object.assign(new Store(), {
    scanPhase: 'idle', analysisPhase: 'pending', scanEpoch: 0, candidates: [manual], ...extra });
  const idle = manualStore();
  assert(idle.canQueue);
  assert(!idle.canClean);
  assert(idle.canReview);
  const manualPlan = idle.review();
  assert(manualPlan && manualPlan.purpose === 'manual' && manualPlan.epoch === 0);
  assert(idle.matches(manualPlan));
  // Automatic suggestions and mixed queues still require canClean.
  const autoOnly = manualStore({ candidates: [auto] });
  assert(!autoOnly.canReview && autoOnly.review() === null);
  const mixed = manualStore({ candidates: [manual, auto] });
  assert(!mixed.canReview && mixed.review() === null);
  // Live changes affecting the marked path still block manual review.
  const changed = manualStore();
  changed.noteChanges(['/Synthetic/Large/sample.tmp/sub']);
  assert(!changed.canReview && changed.review() === null);
  // Scanning, cleaning, analysis replacement, stale/unknown watcher and quick
  // view states block manual review as well as queueing.
  const cleaning = manualStore({ cleaning: true });
  assert(!cleaning.canQueue && !cleaning.canReview && cleaning.review() === null);
  const scanning = manualStore({ scanPhase: 'scanning' });
  assert(!scanning.canQueue && !scanning.canReview && scanning.review() === null);
  const analysisBusy = manualStore({ scanPhase: 'completed', analysisPhase: 'ready', analysisBusy: true });
  assert(!analysisBusy.canQueue && !analysisBusy.canReview && analysisBusy.review() === null);
  const watcherStale = manualStore({ stale: true });
  assert(!watcherStale.canReview && watcherStale.review() === null);
  const gap = manualStore({ changeGap: true });
  assert(!gap.canReview && gap.review() === null);
  const uncertain = manualStore({ uncertainEpoch: 0 });
  assert(uncertain.awaitingVerification);
  assert(!uncertain.canReview && uncertain.review() === null);
  // A completed scan keeps the existing formal batch shape.
  const ready = manualStore({ scanPhase: 'completed', analysisPhase: 'ready', scanEpoch: 1 });
  assert(ready.canClean && ready.canReview);
  assert.equal(ready.review().purpose, 'formal');
  // Manual cleaning requires the exact plan to still match store state.
  const wrongPurpose = { ...manualPlan, purpose: 'preview' };
  await idle.clean(wrongPurpose, false);
  assert(!idle.cleaning && !idle.receipt);
  console.log('idle manual review allowed; auto, live-change, concurrent and rebuilding states stay gated');
  const s=new Store();
  s.handleBatch(batch(rows(2)));
  const first=s.loadChildren('/',true), second=s.loadChildren('/',true);
  calls[1].resolve({children:[],pending:false}); await second;
  calls[0].resolve({children:rows(3).slice(1),pending:false}); await first;
  assert.equal(s.listEntries.length,0);
  const grant=s.grantPermission({path:'/x',id:'x'});
  s.scanEpoch++;
  picked.resolve('/x');await grant;
  assert.equal(grants,0);
  s.handleBatch(batch(rows(3)));assert.equal(s.listEntries.length,0);
  const fast=new Store();
  const request=fast.startScope('new','/');
  fast.early.push(batch(rows(0),[],42));
  starter.resolve(42);await request;
  assert.equal(fast.analyzed,true);
  assert.equal(fast.scanning,false);
  const cold=deferred();
  const code=read('sizeCache.ts').replace(/import[^;]+;/g,'').replaceAll('export ','');
  const cache=new Function('dirSizePeek','dirSizesTree','clearSizeTree',compile(code+'\nreturn {sizesFor,clearSizeCache,peekSize,invalidateSizeScope};'))(
    async()=>[{path:'/a',size:9,verified:true}],()=>cold.promise,async()=>{});
  const late=cache.sizesFor(['/a'],true);
  await cache.clearSizeCache();
  cold.resolve([{path:'/a',size:100,partial:false}]);
  assert.equal((await late).size,0);
  assert.equal(cache.peekSize('/a'),null);
  const peer=deferred();
  const scoped=new Function('dirSizePeek','dirSizesTree','clearSizeTree',compile(code+'\nreturn {sizesFor,invalidateSizeScope,peekSize};'))(
    async()=>[],()=>peer.promise,async()=>{});
  const reading=scoped.sizesFor(['/a/x','/ab'],true);
  scoped.invalidateSizeScope('/a');
  peer.resolve([{path:'/a/x',size:1,partial:false},{path:'/ab',size:2,partial:false}]);
  assert.deepEqual([...(await reading)],[['/ab',2]]);
  assert.equal(scoped.peekSize('/a/x'),null);
  assert.equal(scoped.peekSize('/ab'),2);
  console.log('late navigation, old grant, stale batch, early completion, late measurement OK');
})().catch(e=>{console.error(e);process.exitCode=1});
