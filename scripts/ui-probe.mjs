// Run from this checkout. Only expose the isolated build and synthetic frames.
import {build} from 'vite';
import {spawn} from 'node:child_process';
import {createServer} from 'node:http';
import {mkdtempSync,readFileSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {createInterface} from 'node:readline';
const scratch=mkdtempSync('/tmp/sift-frames-');
console.log(scratch);
const out=join(scratch,'out');
await build({logLevel:'warn',build:{outDir:out,rollupOptions:{input:'scripts/ui-probe.html'}}});
for(const view of [0,2]){
 const {promise,resolve,reject}=Promise.withResolvers();
 let child, importTest;
 const server=createServer((req,res)=>{
   if(req.url==='/result'){
     let s='';req.on('data',chunk=>s+=chunk);req.on('end',()=>{res.end();resolve(JSON.parse(s))});return;
   }
   if(req.url==='/import'&&!importTest){
     importTest=spawn('cargo',['test','--locked','--offline','-p','sift','--lib','watcher::tests::subscription_import_replay','--','--nocapture'],
       {env:{...process.env,SIFT_IMPORT_FRAMES:'1',TMPDIR:scratch,CARGO_TARGET_DIR:process.env.CARGO_TARGET_DIR||join(scratch,'target')},stdio:['ignore','pipe','inherit']});
     let levels;
     createInterface({input:importTest.stdout}).on('line',s=>{if(s.startsWith('IMPORT '))levels=s.slice(7)});
     importTest.on('close',code=>{res.end(levels);if(code||!levels)reject(Error('import exit '+code))});return;
   }
   if(req.url==='/frames'&&!child){
     res.writeHead(200,{'Content-Type':'application/x-ndjson'});
     child=spawn('cargo',['test','--locked','--offline','-p','sift','--lib','watcher::tests::deep_change_latency','--','--ignored','--nocapture'],
       {env:{...process.env,TMPDIR:scratch,CARGO_TARGET_DIR:process.env.CARGO_TARGET_DIR||join(scratch,'target')},stdio:['ignore','pipe','inherit']});
     createInterface({input:child.stdout}).on('line',s=>{if(s.startsWith('FRAME '))res.write(s.slice(6)+'\n')});
     child.on('close',code=>{res.end();if(code)reject(Error('test exit '+code))});return;
   }
   const path=req.url.split('?')[0];
   if(path!=='/scripts/ui-probe.html'&&!/^\/assets\/[\w.-]+$/.test(path)){res.writeHead(404);res.end();return}
   res.setHeader('Content-Type',path.endsWith('html')?'text/html':path.endsWith('css')?'text/css':'text/javascript');
   res.end(readFileSync(join(out,path)));
 });
 await new Promise(r=>server.listen(0,'127.0.0.1',r));
 const chrome=spawn('/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',[
   '--headless','--user-data-dir='+join(scratch,'profile'+view),'--disable-extensions','--disable-background-networking','--disable-sync','--no-first-run','--disable-component-update','--disable-default-apps','--no-default-browser-check','--use-mock-keychain','--proxy-server=127.0.0.1:1','--proxy-bypass-list=127.0.0.1',
   'http://127.0.0.1:'+server.address().port+'/scripts/ui-probe.html?view='+view],{stdio:'ignore'});
 const timer=setTimeout(()=>reject(Error('probe timed out')),90000);
 try{
   const data=await promise;
   writeFileSync(join(scratch,'view'+view+'.json'),JSON.stringify(data));
   if(data.error)throw Error(data.error);
   console.log('view',view,data.checks.length,'checks',data.samples.map(s=>s.visibleMs),'longTasks',data.longTasks);
 }finally{clearTimeout(timer);chrome.kill();server.close();server.closeAllConnections();}
}
