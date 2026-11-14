// Tests only the owner-designated pane. Never accepts a selected history command.
import assert from 'node:assert/strict';
import { execFile, spawn, type ChildProcess } from 'node:child_process';
import { mkdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { fileURLToPath } from 'node:url';

const execute = promisify(execFile);
const pane = process.argv[2];
if (pane !== '%286') throw new Error('This run is authorized only for test pane %286');
const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const scratch = join(root,'.tmp','ux-probe');
const fixtures = join(root,'.tmp','ux-fixtures');
const hostFix = process.env.FLAZSH_TEST_LEGACY_HOST_FIX === '1';
const nativePrompt = process.env.FLAZSH_TEST_NATIVE_PROMPT === '1';
let daemon: ChildProcess | undefined;
let nativeAttached = false;
const runId = Date.now().toString(36);
let commandId = 0;
const quote = (value: string) => "'"+value.replaceAll("'", "'\\''")+"'";
const pause = (ms: number) => new Promise(resolve => setTimeout(resolve,ms));
async function tmux(...args: string[]): Promise<string> {
  return (await execute('tmux',args,{timeout:5000,maxBuffer:1024*1024})).stdout;
}
async function text(value: string): Promise<void> { await tmux('send-keys','-t',pane!,'-l',value); }
async function keys(...value: string[]): Promise<void> { await tmux('send-keys','-t',pane!,...value); }
async function screen(): Promise<string> { return tmux('capture-pane','-p','-t',pane!,'-S','-40'); }
async function until(check:()=>Promise<boolean>,description:string,timeout=4000):Promise<void> {
  const end=Date.now()+timeout;
  while(Date.now()<end) {if(await check())return; await pause(25);}
  throw new Error('Timed out: '+description);
}
async function command(value:string,marker:string,pure=false):Promise<void> {
  const unique = pure ? marker : `${marker}_${runId}_${++commandId}`;
  const boundary = marker.length+1;
  const sent = pure ? value : `${value}; print -r -- ${quote(unique.slice(0,boundary))}${quote(unique.slice(boundary))}`;
  await text(sent); await keys('Enter');
  await until(async()=> (await screen()).split('\n').some(line=>line.trim()===unique),unique);
  await pause(50);
}
interface Editor { buffer:string; suggestion:string; cursor:number; keymap:string; revision:number }
async function editor():Promise<Editor> {
  await rm(join(scratch,'captured'),{force:true});
  await keys('C-x','C-b');
  await until(async()=>{try{await readFile(join(scratch,'captured'));return true;}catch{return false;}},'editor snapshot');
  const [buffer,suggestion,cursor,keymap,revision]=await Promise.all(['buffer','postdisplay','cursor','keymap','prompt_revision'].map(name=>readFile(join(scratch,name),'utf8')));
  return {buffer,suggestion,cursor:Number(cursor.trim()),keymap:keymap.trim(),revision:Number(revision.trim())};
}
const results:Array<{feature:string;pass:boolean;detail:string}>=[];
async function check(feature:string,body:()=>Promise<string>):Promise<void> {
  try{results.push({feature,pass:true,detail:await body()});}
  catch(error){results.push({feature,pass:false,detail:String(error)});}
  await keys('C-c'); await pause(100);
}
await mkdir(scratch,{recursive:true}); await mkdir(fixtures,{recursive:true});
await writeFile(join(fixtures,'flazsh-picked file.txt'),'interactive fixture\n');
await command(`(( $+functions[_flazsh_ux_detach] )) && _flazsh_ux_detach; FLAZSH_TEST_LEGACY_HOST_FIX=${hostFix?'1':'0'} source ${quote(join(root,'tests/integration/attach-probe.zsh'))} ${quote(scratch)}`,'FLAZSH_UX_PROBE_READY');
const seedToken=`FLAZSH_UX_SEED_${runId}_20261107`;
const seed=`print -r -- ${seedToken}`;
const seedPrefix=seed.slice(0,-4);
try {
  if (nativePrompt) {
    const socket = join(scratch,`flazsh-${process.getuid!()}.sock`);
    daemon = spawn(join(root,'target/debug/flazsh'), [], {env:{...process.env,TMPDIR:scratch+'/'},stdio:'ignore'});
    await until(async()=>{try{await stat(socket);return true;}catch{return false;}},'isolated prompt daemon');
    await command(`source ${quote(join(root,'tests/integration/attach-native-prompt.zsh'))} ${quote(socket)} ${quote(join(root,'flazsh-module'))}`,'FLAZSH_NATIVE_PROMPT_READY');
    nativeAttached = true;
  }
  await command(seed,seedToken,true);
  await check('typing and autosuggestion',async()=>{
    const prefix=seedPrefix;
    await text(prefix);
    await pause(150);
    let captured:Editor|undefined;
    try {
      await until(async()=>{captured=await editor();return captured.buffer===prefix&&captured.suggestion==='1107';},'matching ghost suggestion');
    } catch(error) { throw new Error(`${error}; last editor=${JSON.stringify(captured)}`); }
    return 'Exact prefix retained; correct ghost suffix shown';
  });
  await check('End accepts autosuggestion',async()=>{
    await text(seedPrefix); await pause(150); await keys('End');
    assert.equal((await editor()).buffer,seed);
    return 'Full suggestion accepted without executing';
  });
  await check('Ctrl+R history selection',async()=>{
    await keys('C-r'); await pause(100); await text(seedToken);
    await until(async()=> {
      const view=await tmux('capture-pane','-p','-t',pane!,'-S','0');
      return /\b1\/\d+\b/.test(view) && view.split('\n').some(line=>/^\s*│\s*▌/.test(line)&&line.includes('print -r --'));
    },'unique history candidate loaded');
    await keys('Enter'); await pause(100);
    assert.ok((await editor()).buffer.includes(seedToken));
    return 'History selection restores editable command; no execution';
  });
  await command(`cd ${quote(fixtures)}; print -r -- FLAZSH_UX_FIXTURES_READY`,'FLAZSH_UX_FIXTURES_READY');
  await check('Ctrl+T file selection and quoting',async()=>{
    await keys('C-t'); await pause(100); await text('flazsh-picked');
    await until(async()=> (await tmux('capture-pane','-p','-t',pane!,'-S','0')).split('\n').some(line=>/^\s*│\s*▌/.test(line)&&line.includes('flazsh-picked file.txt')),'file candidate loaded');
    await keys('Enter'); await pause(100);
    const captured=await editor();
    assert.ok(captured.buffer.includes('flazsh-picked')&&captured.buffer.includes('file.txt'));
    assert.ok(captured.buffer.includes('\\ ')||captured.buffer.includes("'")||captured.buffer.includes('"'),'spaces must be shell-quoted');
    return 'File with spaces inserted with shell quoting';
  });
  await check('Tab file completion',async()=>{
    await text('cat flazsh-pick'); await keys('Tab'); await pause(300);
    assert.ok((await editor()).buffer.includes('file.txt'));
    return 'Unique filename completed';
  });
  await check('Unicode editing and cursor movement',async()=>{
    const input="print 'naïve π 🦀'";
    await text(input); await keys('Left','Left');
    const captured=await editor();
    assert.equal(captured.buffer,input);
    assert.equal(captured.cursor,Array.from(input).length-2);
    return 'Multibyte text retained; cursor advances by characters';
  });
  await check('vi command and insert modes',async()=>{
    await text('abcdef'); await keys('Escape','h');
    assert.equal((await editor()).keymap,'vicmd');
    await keys('i'); assert.ok(['viins','main'].includes((await editor()).keymap));
    return 'Escape enters command mode; i returns to insert mode';
  });
  if (nativePrompt) await check('native asynchronous prompt preserves editor',async()=>{
    const input="print 'naïve π 🦀'";
    await text(input); await keys('Left','Left');
    const before = await editor();
    await keys('C-x','C-p');
    let after:Editor|undefined;
    await until(async()=>{after=await editor();return after.revision>before.revision;},'native prompt repaint');
    assert.equal(after!.buffer,input);
    assert.equal(after!.cursor,before.cursor);
    assert.equal(after!.keymap,before.keymap);
    return 'Real daemon reply triggers ZLE repaint; Unicode buffer, cursor and keymap remain intact';
  });
} finally {
  await writeFile(join(root,'.tmp','interactive-results.json'),JSON.stringify({pane,scope:'current_shell_inline_widgets',legacyHostFix:hostFix,nativePrompt,results},null,2)+'\n');
  await tmux('display-popup','-C','-t',pane!);
  await keys('C-c'); await pause(50);
  try {
    await command(`${nativeAttached?'_flazsh_test_native_detach; ':''}_flazsh_ux_detach; cd; print -r -- FLAZSH_UX_TESTS_FINISHED`,'FLAZSH_UX_TESTS_FINISHED');
  } catch(error) { results.push({feature:'probe cleanup',pass:false,detail:String(error)}); }
  await writeFile(join(root,'.tmp','interactive-results.json'),JSON.stringify({pane,scope:'current_shell_inline_widgets',legacyHostFix:hostFix,nativePrompt,results},null,2)+'\n');
  daemon?.kill('SIGTERM');
}
console.log(JSON.stringify(results,null,2));
if(results.some(result=>!result.pass))process.exitCode=1;
