import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtemp, rm, stat } from 'node:fs/promises';
import { createServer, type Socket } from 'node:net';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const moduleDirectory = resolve(process.env.FLAZSH_TEST_MODULE_DIR ?? join(root, 'flazsh-module'));
const init = 'module_path=("$FLAZSH_TEST_MODULE_DIR" $module_path); zmodload flazsh || exit 80; zmodload -e flazsh || exit 81;';

interface ShellResult { status: number | null; stdout: string; stderr: string }

async function shell(script: string, directory: string, interactive = false): Promise<ShellResult> {
  await stat(join(moduleDirectory, 'flazsh.so'));
  return new Promise((resolve, reject) => {
    const child = spawn('/bin/zsh', interactive ? ['-dfi'] : ['-df', '-c', script], {
      env: {
        ...process.env,
        TMPDIR: directory + '/',
        FLAZSH_TEST_MODULE_DIR: moduleDirectory,
        FLAZSH_SOCKET: join(directory, `flazsh-${process.getuid!()}.sock`),
        FLAZSH_PROMPT: '1', FLAZSH_HIST: '1', FLAZSH_SUGGEST: '1',
      },
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    let stdout = '', stderr = '';
    const timeout = setTimeout(() => {
      child.kill('SIGKILL');
      reject(new Error('Shell blocked for 3 seconds while flazsh was unavailable'));
    }, 3000);
    child.stdout.on('data', chunk => { stdout += chunk; });
    child.stderr.on('data', chunk => { stderr += chunk; });
    child.once('error', error => { clearTimeout(timeout); reject(error); });
    child.once('close', status => { clearTimeout(timeout); resolve({ status, stdout, stderr }); });
    child.stdin.end(interactive ? script + '\nexit\n' : undefined);
  });
}

test('system zsh loads and repeatedly unloads the native module', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-module-load-'));
  try {
    const result = await shell(`repeat 25 { ${init} zmodload -u flazsh || exit 82; }; print -r -- FLAZSH_LOAD_OK`, directory);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /FLAZSH_LOAD_OK/);
  } finally { await rm(directory, { recursive: true, force: true }); }
});

test('interactive shell stays usable when the daemon is absent', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-no-daemon-'));
  try {
    const result = await shell(`${init}\nprint -r -- FLAZSH_ABSENT_OK`, directory, true);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /FLAZSH_ABSENT_OK/);
  } finally { await rm(directory, { recursive: true, force: true }); }
});

test('session identity survives module reload', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-session-'));
  try {
    const result = await shell(init + ' original=$_FLAZSH_SESSION; zmodload -u flazsh; zmodload flazsh || exit 83; [[ $original == $_FLAZSH_SESSION && ${#original} == 32 ]] || exit 84; print -r -- FLAZSH_SESSION_OK', directory);
    assert.equal(result.status,0,result.stderr);
    assert.match(result.stdout,/FLAZSH_SESSION_OK/);
  } finally { await rm(directory,{recursive:true,force:true}); }
});

test('native transport handles fragmented replies and isolates subshells', async () => {
  const directory = await mkdtemp(join(tmpdir(),'flazsh-roundtrip-'));
  const connections = new Set<Socket>();
  let accepted = 0;
  const server = createServer(socket => {
    accepted++;
    connections.add(socket);
    socket.on('error',()=>{});
    socket.on('close',()=>connections.delete(socket));
    let pending=Buffer.alloc(0);
    let outgoing=Promise.resolve();
    socket.on('data',chunk=>{
      pending=Buffer.concat([pending,chunk]);
      for (;;) {
        const newline=pending.indexOf(10);
        if(newline<0)return;
        const [length,request,op]=pending.subarray(0,newline).toString().split('\t');
        const size=Number(length);
        if(pending.length<newline+1+size)return;
        const payload=pending.subarray(newline+1,newline+1+size);
        const response=Buffer.concat([Buffer.from(`${size}\t${request}\t${op==='PING'?'PONG':'HELLO_ACK'}\n`),payload]);
        outgoing=outgoing.then(()=>new Promise<void>(resolve=>{
          socket.write(response.subarray(0,3));
          setTimeout(()=>{socket.write(response.subarray(3));resolve();},5);
        }));
        pending=pending.subarray(newline+1+size);
      }
    });
  });
  try {
    await new Promise<void>((resolve,reject)=>{server.once('error',reject);server.listen(join(directory,`flazsh-${process.getuid!()}.sock`),resolve);});
    const result=await shell(`${init} zmodload zsh/zselect; flazsh ping 'π'; for i in {1..100}; do flazsh pump; [[ $_FLAZSH_LAST_OP == PONG ]] && break; zselect -t 1; done; [[ $_FLAZSH_LAST_REPLY == π ]] || exit 85; child=$(flazsh status); [[ $child == *'"connected":false'* ]] || exit 86; flazsh status; print -r -- FLAZSH_ROUNDTRIP_OK`,directory);
    assert.equal(result.status,0,result.stderr);
    assert.match(result.stdout,/FLAZSH_ROUNDTRIP_OK/);
    assert.match(result.stdout,/"connected":true/);
    assert.equal(accepted,1,'A subshell must not create a second daemon session');
  } finally {
    for(const socket of connections)socket.destroy();
    await new Promise<void>(resolve=>server.close(()=>resolve()));
    await rm(directory,{recursive:true,force:true});
  }
});

test('interactive shell stays usable when the daemon accepts but never responds', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-stalled-daemon-'));
  const connections = new Set<Socket>();
  let accepted = 0;
  const server = createServer(socket => {
    accepted++;
    connections.add(socket);
    socket.on('error', () => {});
    socket.on('close', () => connections.delete(socket));
    socket.pause();
  });
  try {
    await new Promise<void>((resolve, reject) => {
      server.once('error', reject);
      server.listen(join(directory, `flazsh-${process.getuid!()}.sock`), resolve);
    });
    const result = await shell(`${init}\nprint -r -- FLAZSH_STALLED_OK`, directory, true);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /FLAZSH_STALLED_OK/);
    assert.ok(accepted > 0, 'The module must actually attempt to connect to the stalled test daemon');
  } finally {
    for (const socket of connections) socket.destroy();
    await new Promise<void>(resolve => server.close(() => resolve()));
    await rm(directory, { recursive: true, force: true });
  }
});

// Fake daemon: HELLO_ACK for everything, and PROMPT_RESULT after `delay` ms.
function promptDaemon(delay: number, seen: string[]) {
  const sockets = new Set<Socket>();
  const field = (text: string) => `${Buffer.byteLength(text)}\t${text}`;
  const server = createServer(socket => {
    sockets.add(socket);
    socket.on('error', () => {});
    socket.on('close', () => sockets.delete(socket));
    let pending = Buffer.alloc(0);
    socket.on('data', chunk => {
      pending = Buffer.concat([pending, chunk]);
      for (;;) {
        const newline = pending.indexOf(10);
        if (newline < 0) return;
        const [length, request, op] = pending.subarray(0, newline).toString().split('\t');
        const size = Number(length);
        if (pending.length < newline + 1 + size) return;
        const payload = pending.subarray(newline + 1, newline + 1 + size);
        pending = pending.subarray(newline + 1 + size);
        seen.push(op);
        const fields: string[] = [];
        for (let at = 0; at < payload.length;) {
          const tab = payload.indexOf(9, at);
          const len = Number(payload.subarray(at, tab).toString());
          fields.push(payload.subarray(tab + 1, tab + 1 + len).toString());
          at = tab + 1 + len;
        }
        const reply = (name: string, values: string[], wait: number) => {
          const body = values.map(field).join('');
          setTimeout(() => socket.write(`${Buffer.byteLength(body)}\t${request}\t${name}\n${body}`), wait);
        };
        if (op === 'HELLO') reply('HELLO_ACK', [fields[0], '0', '0', '0', '1', 'transport,prompt', '1'], 0);
        else if (op === 'PROMPT_CONTEXT') reply('PROMPT_RESULT', [fields[0], '0', '0', fields[3], '', 'DAEMON-PROMPT', '0', ''], delay);
      }
    });
  });
  return { server, sockets };
}

test('a signal during the prompt wait does not discard a timely daemon prompt', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-eintr-'));
  const seen: string[] = [];
  const { server, sockets } = promptDaemon(40, seen);
  try {
    await new Promise<void>((resolve, reject) => { server.once('error', reject); server.listen(join(directory, `flazsh-${process.getuid!()}.sock`), resolve); });
    // SIGCHLD from a background child lands inside poll() while the reply is pending.
    const result = await shell(`${init} flazsh pump; zmodload zsh/zselect; zselect -t 10; trap : USR1; (sleep 0.02; kill -USR1 $$) &; flazsh prompt 0; print -r -- "rc=$? prompt=$_FLAZSH_PROMPT"`, directory);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /prompt=DAEMON-PROMPT/);
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise<void>(resolve => server.close(() => resolve()));
    await rm(directory, { recursive: true, force: true });
  }
});
