// Pipe the Rust deep_change_latency test through the real AppStore methods.
// Only commands and Svelte state wrappers are simulated. No WebView.
const ts=require("typescript"),fs=require("fs"),assert=require("node:assert/strict");
const code=fs.readFileSync("src/lib/store.svelte.ts","utf8");
const source=ts.createSourceFile("store.ts",code,ts.ScriptTarget.Latest,true);
const klass=source.statements.find(n=>n.name?.text==="AppStore");
const methods=["acceptVersion","currentNode","parentNodeOf","MAX_CACHED_TREE_NODES","cacheNode","touch","dropNode",
 "evictCache","rememberChildren","rebuildCurrentEntries","sortedDirectories","listEntries","applyRevision","observeScope","loadChildren","refreshCurrentFiles"];
const body=`class AppStore{
  seenPaths=new Map();observedRevision=0;scanEpoch=1;generation=1;storeRevision=0;revision=0;filesSeq=0;childSeq=0;drillRevision=0;sizeRevision=0;
  childIds=new Map();nodeByPath=new Map();settledChildren=new Set();currentFiles=[];
  findings=[{size:100}];selectedIds=new Set(["old"]);
  ${methods.map(m=>klass.members.find(x=>x.name?.text===m).getText(source)).join("\n")}
}
return AppStore;`;
let event;
function entries(p){
 return event.listings.find(l=>l.path===p).entries.map(e=>({...e,id:e.path,parentId:p,
    size:e.isDir?event.sizes.find(s=>s.path===e.path).size:e.size,status:"ok",pending:false}));
}
const noop=()=>{};
const Store=new Function("scanChildren","listDirFiles","resetListings","resetSizes","seedSize","parentPathOf",
 ts.transpile(body,{target:ts.ScriptTarget.ES2022}))(async p=>({children:entries(p).filter(e=>e.isDir),pending:false}),async p=>entries(p),noop,noop,noop,p=>require("path").dirname(p));
const samples=[],views=[0,1,2,3].map(()=>new Store());
(async()=>{
 for await(const line of require("readline").createInterface({input:process.stdin})){
  if(!line.startsWith("FRAME "))continue;
  event=JSON.parse(line.slice(6));
  const sample={op:event.op,store_us:event.us,visible_ms:[]};
  for(const [i,s] of views.entries()){
   const p=event.sizes[i].path;
   if(!s.currentNodePath){s.currentNodePath=p;s.cacheNode({id:p,path:p,isDir:true});}
   assert.equal(s.currentNodePath,p);
   s.applyRevision(event);
   await new Promise(setImmediate);
   assert.equal(s.currentNode.size,event.sizes[i].size);
   assert.equal(s.analysisStale,true);
   assert.equal(s.findings.length,0);
   assert.equal(s.selectedIds.size,0);
   const rows=x=>x.map(e=>[e.path,e.size]).sort();
   assert.deepEqual(rows(s.listEntries),rows(entries(p)));
   sample.visible_ms.push(Date.now()-event.wall);
  }
  samples.push(sample);
  console.log(JSON.stringify(sample));
 }
 assert(samples.length>=24);
 for(const i of [0,1,2,3]){
  const a=samples.map(s=>s.visible_ms[i]).sort((x,y)=>x-y);
  console.error("view",i,"n",a.length,"p50/p95/max",...[.5,.95,1].map(q=>a[Math.ceil(a.length*q)-1]));
 }
})().catch(err=>{console.error(err);process.exit(1);});
