import assert from 'node:assert/strict';
import { spawn, execFile } from 'node:child_process';
import { mkdtemp, readFile, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';
import { fileURLToPath } from 'node:url';

const root=resolve(dirname(fileURLToPath(import.meta.url)),'../..');
test('read-only daemon detail renders sanitized legacy occurrence without sqlite3 process',async()=>{
 const directory=await mkdtemp(join(tmpdir(),'flazsh-detail-'));
 const databasePath=join(directory,'legacy.db');
 const database=new DatabaseSync(databasePath);
 database.exec(`CREATE TABLE commands(id INTEGER PRIMARY KEY,argv TEXT);
 CREATE TABLE places(id INTEGER PRIMARY KEY,host TEXT,dir TEXT);
 CREATE TABLE history(id INTEGER PRIMARY KEY,session INTEGER,command_id INTEGER,place_id INTEGER,exit_status INTEGER,start_time INTEGER,duration INTEGER);`);
 database.prepare('INSERT INTO commands VALUES(1,?)').run("printf 'naïve π'\n\u001b[2J");
 const longCommand="printf '"+'中'.repeat(7000)+"'\nTRANSFER_TAIL";
 database.prepare('INSERT INTO commands VALUES(2,?)').run(longCommand);
 database.prepare('INSERT INTO places VALUES(1,?,?)').run('test-host','/project');
 database.exec('INSERT INTO history VALUES(1,7,1,1,17,1794000000,2)');
 database.exec('INSERT INTO history VALUES(2,7,2,1,0,1794000001,1)');
 database.close();
 const before=await readFile(databasePath);
 const env={...process.env,TMPDIR:directory+'/',FLAZSH_LOCK:join(directory,'daemon.lock'),FLAZSH_HISTORY_DB:databasePath,FLAZSH_HISTORY_MODE:'read-only',FLAZSH_SOCKET:join(directory,`flazsh-${process.getuid!()}.sock`)};
 const daemon=spawn(join(root,'target/debug/flazsh'),[],{env,stdio:['ignore','pipe','pipe']});
 let logs='';daemon.stdout!.on('data',chunk=>{logs+=chunk});daemon.stderr!.on('data',chunk=>{logs+=chunk});
 try {
  for(let attempt=0;;attempt++){
   try{await stat(env.FLAZSH_SOCKET);break}catch{if(attempt>=200)throw Error('daemon not ready: '+logs);await delay(10)}
  }
  const {stdout,stderr}=await promisify(execFile)('/bin/zsh',['-dfc',`source "$FLAZSH_HISTORY_PREVIEW"; histdb-detail ignored 1`],{
   env:{...env,FLAZSH_CTL:join(root,'target/debug/flazsh-ctl'),FLAZSH_PREVIEW_SOCKET:env.FLAZSH_SOCKET,FLAZSH_HISTORY_PREVIEW:join(root,'flazsh-module/history-preview.zsh')},timeout:3000});
  assert.match(stdout,/Last run/);assert.match(stdout,/17/);assert.match(stdout,/naïve π/);
  assert.ok(!stdout.includes('\u001b[2J'),'terminal text must be sanitized');
  assert.ok(!stderr.includes('direct `sqlite3`'),'preview must use the daemon');
  const longResult=await promisify(execFile)(join(root,'target/debug/flazsh-ctl'),['detail','2'],{env,timeout:3000,maxBuffer:1024*1024});
  assert.ok(longResult.stdout.includes(longCommand),'coalesced chunk transfer must preserve the entire Unicode command');
  assert.deepEqual(await readFile(databasePath),before,'read-only startup/detail must not migrate live history');
 } finally {
  if(daemon.exitCode===null&&daemon.signalCode===null)await new Promise<void>(resolve=>{daemon.once('exit',()=>resolve());daemon.kill('SIGTERM')});
  await rm(directory,{recursive:true,force:true});
 }
});
