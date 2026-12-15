// Run against the actual TS methods without a WebView or access to real files.
const assert = require('node:assert/strict');
const ts = require('typescript');
const fs = require('node:fs');
const read = path => fs.readFileSync('src/lib/' + path, 'utf8');
const file = ts.createSourceFile('store.ts', read('store.svelte.ts'), ts.ScriptTarget.Latest, true);
const klass = file.statements.find(n => n.name?.text === 'AppStore');
const methods = ['currentNode', 'parentNodeOf', 'MAX_CACHED_TREE_NODES', 'cacheNode', 'touch',
  'dropNode', 'evictCache', 'rememberChildren', 'rebuildCurrentEntries',
  'handleBatch', 'scanning', 'syncSubscription', 'adoptSnapshot', 'loadChildren', 'grantPermission', 'handleScanDone', 'startScope', 'clean'];
const src = `class Store {
  nodeByPath=new Map();cacheOrder=[];childIds=new Map();settledChildren=new Set();
  scanEpoch=1;currentFiles=[];scanStopWaiters=new Map();generation=1;childSeq=0;
  volumes=[{id:'new',mountPoint:'/'}];refreshCurrentFiles(){} watchCurrentDir(){}
  resetScanState(){this.scanPhase='scanning'}
  snapshotSeq=0;revision=0;observedRevision=0;
  async runAnalysis(){this.analyzed=true}
  ${methods.map(m => klass.members.find(n=>n.name?.text===m).getText(file)).join('\n')}
}
return Store;`;
const compile = s=>ts.transpile(s,{target:ts.ScriptTarget.ES2022});
const deferred = () => Promise.withResolvers();
const calls=[];
const picked=deferred(), starter=deferred();
let grants=0;
const Store = new Function('parentPathOf','scanChildren','pickDirectory','resolvePermission','startScan','scanSubscription',
  compile(src.replaceAll('AppStore.', 'Store.')))(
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
    store.handleBatch(batch([],all.slice(1).map((r,i)=>({...r,size:i}))));
    assert.equal(store.listEntries.length,n);
    assert.equal(store.listEntries[0].size,n-1);
    assert.equal(store.listEntries.at(-1).size,0);
    console.log(n,'children OK');
  }
  // Exercise the execution guard independently of disabled UI / cleared IDs.
  const stale = new Store();
  stale.analysisStale = true;
  stale.candidates = [{ path: '/Synthetic/Large/sample.tmp', size: 4096 }];
  for (const automatic of [false, true]) {
    assert.equal(await stale.clean(automatic), 0);
    assert(!stale.cleaning);
  }
  console.log('stale manual and automatic cleaning blocked with a nonempty queue');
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
  const request=fast.startScope('new');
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
