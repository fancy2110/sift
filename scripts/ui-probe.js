// Isolated component driver. No native command can leave this mock.
import {mount,tick} from 'svelte';
import Explorer from '../src/lib/components/ExplorerColumns.svelte';
import {store} from '../src/lib/store.svelte';
import {formatSize} from '../src/lib/format';
const view=Number(new URL(location.href).searchParams.get('view'));
const results={view,samples:[],checks:[],longTasks:[]};
new PerformanceObserver(events=>results.longTasks.push(...events.getEntries().map(e=>e.duration))).observe({entryTypes:['longtask']});
const listeners={};
let epoch=7,revision=0,root='/fixture',path=root,entries=[],snapshotRead=false;
const row=(size,quality='exact',name='entry',isDir=true)=>({size,name,path:path+'/'+name,isDir,sizeVerified:quality==='exact',quality,special:false});
const emit=(event,payload)=>listeners[event]({payload});
const frame=async()=>{await tick();await new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r)))};
const check=(ok,label)=>{if(!ok)throw Error(label+' '+document.querySelector('.fx-main')?.innerText?.slice(0,160));results.checks.push(label)};
const text=()=>document.querySelector('.fx-size')?.innerText;
const report=()=>fetch('/result',{method:'POST',body:JSON.stringify(results)});
let wide=false;
const previews=[];
window.__TAURI_INTERNALS__={transformCallback:f=>f,invoke:async(c,a)=>{
 switch(c){
 case 'plugin:event|listen':listeners[a.event]=a.handler;return 1;
 case 'scan_subscription':{
   if(!snapshotRead){
     snapshotRead=true;
     emit('store://sizes-changed',{epoch,revision:1,path:root,size:4096,exact:true,quality:'exact'});
   }
   return {epoch,root,running:false,revision,storeRevision:revision,analysisStale:false,stale:false};
 }
 case 'file_preview':return new Promise(resolve=>previews.push(resolve));
 case 'analyze_current':return {findings:[]};
 case 'list_dir_entries':{
   if(wide){
     const offset=a.cursor?.offset??0;
     return {path,entries:Array.from({length:300},(_,i)=>row(4096,'exact','d'+(i+offset),false)),
       cursor:{offset:offset+300,snapshot:1,revision},summary:{count:100000,bytes:409600000,unknown:0,estimated:0,rejected:0}};
   }
   return {path:a.path,entries:structuredClone(entries),pending:false};
 }
 case 'list_volumes':return [{id:'v',mountPoint:root,name:'test',totalBytes:99999,availableBytes:90000}];
 case 'dir_size_peek':case 'dir_sizes_tree':return a.paths.map(p=>({path:p,size:0,partial:true,verified:false,quality:'rejected'}));
 default:return [];
 }
}};
const publish=()=>emit('fs://revision',{epoch,revision:++revision,storeRevision:revision,stale:false,rejected:[],sizes:[{path,size:entries[0]?.size??0,quality:'exact',exact:true}]});
async function run(){
  await store.init();
  entries=[row(4096)];
  await store.openExplorer(path);
  mount(Explorer,{target:document.querySelector('#mount')});await frame();
  check(text()==='4.0 KB','idle');
  for(const [v,q,dir,out] of [[8192,'exact',true,'8.0 KB'],[0,'exact',true,'0 B'],[0,'exact',false,'0 B'],[0,'rejected',true,'denied'],[25,'partial',true,'≥ 25 B'],[6,'estimated',true,'≈ 6 B']]){
    entries=[row(v,q,'entry',dir)];publish();await frame();
    check(out==='denied'?text()&&text()!=='…'&&text()!=='0 B':text()===out,'row '+out);
  }
  entries=[row(4096),row(4096,'exact','other')];publish();await frame();
  for(const [p,r,n] of [['entry',19,8192],['other',19,8192],['entry',18,4096]]){
    emit('store://sizes-changed',{epoch,path:path+'/'+p,size:n,revision:r,quality:'exact',exact:true});
  }
  await frame();check(store.explorerTotal===16384 && text()==='8.0 KB','19 before 18 plus peer');
  emit('store://folders-failed',{epoch,path:path+'/entry',quality:'rejected',revision:18,error:'denied'});
  await frame();check(text()==='8.0 KB','late rejection discarded');
  emit('store://folders-failed',{epoch,path:path+'/entry',quality:'rejected',revision:20,error:'denied'});
  await frame();check(store.explorerTotal===8192 && store.explorerQuality==='partial','rejected child excluded');
  entries=[row(12288)];revision=22;
  await new Promise(r=>setTimeout(r,1150));await frame();
  check(text()==='12.0 KB','missed tail');
  epoch=8;revision=23;entries=[row(4096)];
  emit('scan://started',epoch);
  emit('fs://stale',epoch);
  await frame();check(store.stale,'handoff buffers stale');
  emit('store://sizes-changed',{epoch:7,path:path+'/entry',size:100,revision:999,quality:'exact',exact:true});
  await frame();check(text()==='4.0 KB','old epoch after replacement');
  entries=[{...row(4096,'exact','f',false),inode:'9007199254740993'}];publish();await frame();
  const first=store.openFilePreview(store.explorerRight[0]);
  entries[0].size=0;
  const listingOnly=()=>emit('fs://revision',{epoch,revision:++revision,storeRevision:revision,stale:false,rejected:[],sizes:[],listingChanged:[path]});
  listingOnly();await frame();
  check(store.explorerSelected?.size===0 && previews.length===2,'listing only refresh');
  previews[1]({size:0});await frame();
  previews[0]({size:4096});await first;
  check(store.explorerPreview?.data?.size===0,'late preview ignored');
  const closing=store.openFilePreview(store.explorerRight[0]);
  store.closeFilePreview();previews[2]({size:42});await closing;
  check(!store.explorerPreview,'late preview after close');
  entries[0].inode='9007199254740994';listingOnly();await frame();
  check(!store.explorerSelected,'same name different inode');
  wide=true;publish();await frame();
  check(document.querySelectorAll('.fx-file').length===300,'first 300');
  document.querySelector('.fx-more').click();await frame();
  check(document.querySelectorAll('.fx-file').length===600 && store.explorerTotal===409600000,'second 300 and total');
  wide=false;epoch=9;revision=0;
  const res=await fetch('/frames');
  const reader=res.body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer='';
  for(;;){
    const {value,done}=await reader.read();if(done)break;buffer+=value;
    while(buffer.includes('\n')){
      const cut=buffer.indexOf('\n'),data=JSON.parse(buffer.slice(0,cut));buffer=buffer.slice(cut+1);
      root=data.sizes[0].path;path=data.sizes[view].path;
      entries=data.listings[view].entries.map(e=>({...e,known:true,quality:'exact',sizeVerified:true,size:e.isDir?data.sizes.find(s=>s.path===e.path).size:e.size}));
      if(!results.samples.length){
        emit('scan://started',epoch);await frame();
        await store.openExplorer(path);
      }
      revision=data.revision;
      emit('fs://revision',{...data,epoch});
      await frame();
      const header=document.querySelector('.fx-folder-meta')?.innerText;
      const sizes=Array.from(document.querySelectorAll('.fx-size')).map(e=>e.innerText).sort();
      const want=entries.map(e=>formatSize(e.size)).sort();
      check(header?.includes(formatSize(data.sizes[view].size)) && JSON.stringify(want)===JSON.stringify(sizes),'frame '+data.revision);
      results.samples.push({op:data.op,storeUs:data.us,visibleMs:Date.now()-data.wall,header,sizes});
    }
  }
  check(results.samples.length>=24,'complete');
  if(view===0){
    const levels=await (await fetch('/import')).json();
    check(levels.length===28,'27 levels and import root');
    results.importFrames=[];
    for (const level of levels){
      path=level.path;
      entries=level.entries;
      await store.openExplorer(path);
      await frame();
      const header=document.querySelector('.fx-folder-meta')?.innerText;
      check(text()==='8.0 KB' && header?.includes('8.0 KB'),'import '+results.importFrames.length);
      results.importFrames.push({header,row:text()});
    }
  }
}
run().catch(e=>results.error=String(e)+' '+e.stack).finally(report);
