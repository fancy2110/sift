"""Build isolated trace probes. Run from the checkout with a fresh TMPDIR.
Only the temporary copies of the crates are instrumented. The callback counts
completed SQLite statements on the folder connections, excluding journal I/O.
"""
from pathlib import Path
import os, shutil, subprocess as sp, tempfile
base = "86cdf67b25fb2a39b528f4abb4b3690cb17c5a05"
d = Path(tempfile.mkdtemp(prefix="sift-sql-")).resolve()
print(d,flush=True)
trace = r'''
use std::{cell::Cell,ffi::{CStr,c_void},sync::atomic::{AtomicU64,Ordering::*},time::Instant};
use rusqlite::ffi::*;
static COUNT:[AtomicU64;8]=[const{AtomicU64::new(0)};8];
thread_local!{static START:Cell<Option<Instant>>=const{Cell::new(None)};}
unsafe extern "C" fn trace(event:u32,_:*mut c_void,p:*mut c_void,_:*mut c_void)->i32{
    if event==SQLITE_TRACE_STMT as u32 {START.set(Some(Instant::now()));}
    else if let Some(t)=START.take(){
        let elapsed=t.elapsed().as_nanos() as u64;
        let sql=sqlite3_sql(p.cast());
        if sql.is_null(){return 0}
        let s=CStr::from_ptr(sql).to_bytes();
        if s.starts_with(b"SELECT")||s.starts_with(b"WITH"){bump(0,elapsed)}
        else if s.starts_with(b"COMMIT"){bump(2,elapsed)}
    }
    0
}
pub fn install(db:&rusqlite::Connection){
    unsafe {
        assert_eq!(sqlite3_trace_v2(db.handle(),(SQLITE_TRACE_STMT|SQLITE_TRACE_PROFILE) as u32,Some(trace),std::ptr::null_mut()),0);
    }
}
fn bump(i:usize,ns:u64){COUNT[i].fetch_add(1,Relaxed);COUNT[i+1].fetch_add(ns,Relaxed);}
pub struct Clock(pub usize,pub Instant);
impl Drop for Clock{fn drop(&mut self){bump(self.0,self.1.elapsed().as_nanos() as u64)}}
pub fn start(){for c in &COUNT{c.store(0,Relaxed)}}
pub fn report(){
 let v=COUNT.each_ref().map(|c|c.load(Relaxed));
 println!("trace={}",serde_json::json!({"select":v[0],"select_ns":v[1],"commit":v[2],"commit_ns":v[3],"flush":v[4],"flush_ns":v[5],"miss":v[6],"miss_ns":v[7]}));
}
'''
for side in ('a','b'):
    root=d/side
    root.mkdir()
    archive=sp.Popen(['git','archive',base],stdout=sp.PIPE)
    sp.run(['tar','-x','-C',root],stdin=archive.stdout,check=True)
    assert archive.wait()==0
    if side=='b' and os.environ.get('PREVIOUS_PATCH'):
        sp.run(['git','apply',os.path.abspath(os.environ['PREVIOUS_PATCH'])],cwd=root,check=True)
    elif side=='b':
        for cmd in [['diff','--name-only',base,'--','crates'],['ls-files','--others','--exclude-standard','crates']]:
            for name in sp.check_output(['git',*cmd],text=True).splitlines():
                (root/name).parent.mkdir(exist_ok=True,parents=True)
                shutil.copyfile(name,root/name)
    for name in ('Cargo.lock','crates/sift-store/Cargo.toml','crates/sift-store/examples/bench.rs'):
        (root/name).parent.mkdir(exist_ok=True,parents=True)
        shutil.copyfile(name,root/name)
    src=root/'crates/sift-store/src'
    (src/'sql_trace.rs').write_text(trace)
    with (src/'lib.rs').open('a') as f:f.write('\npub mod sql_trace;\n')
    def edit(path,key,repl):
        p=src/path
        s=p.read_text()
        assert key in s,key
        p.write_text(s.replace(key,repl,1))
    if 'pub inode:' not in (src/'folders.rs').read_text():
        edit('../examples/bench.rs','inode: 0,','')
    def append(path,key,code):edit(path,key,key+'\n'+code)
    append('folder_db.rs','fn worker_loop(conn: &rusqlite::Connection, rx: &Receiver<Msg>, stats: &WorkerStats) {','crate::sql_trace::install(conn);')
    if (src/'scan_write.rs').exists():
        import re
        key=re.search(r'let conn\s*=\s*Connection::open\(path\)\?;', (src/'scan_write.rs').read_text())[0]
        append('scan_write.rs',key,'crate::sql_trace::install(&conn);')
    key='let nodes = std::mem::take(&mut pending.nodes);'
    edit('folders.rs',key,'let _clock=crate::sql_trace::Clock(4,std::time::Instant::now());'+key)
    f=src/'folders.rs'
    s=f.read_text()
    for fn in ('get_node','get_size','children_entry','sizes_for'):
        i=s.index('    fn '+fn+'(')
        j=s.index('self.flush_pending();',i)
        assert j<s.index('\n    }',i)
        s=s[:j]+'let _clock=crate::sql_trace::Clock(6,std::time::Instant::now());'+s[j:]
    f.write_text(s)
    edit('../examples/bench.rs','let t = Instant::now();','sift_store::sql_trace::start();let t = Instant::now();')
    edit('../examples/bench.rs','print!("peak={} ", h.events.peak_bytes());\n    print!(', 'sift_store::sql_trace::report();print!("peak={} ", h.events.peak_bytes());\n    print!(')
    sp.run(['cargo','build','--locked','--offline','--profile','bench-fast','-p','sift-store','--example','bench'],cwd=root,env=dict(os.environ,CARGO_TARGET_DIR=str(d/('target-'+side))),check=True)
