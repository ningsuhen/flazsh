import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { chmod, mkdtemp, rm, stat, writeFile } from 'node:fs/promises';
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
function promptDaemon(delay: number, seen: string[], hintDelay = -1, hintIndex = '2') {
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
        else if (op === 'PROMPT_CONTEXT') {
          // hintDelay >= 0: failure-hint fields F10-F13 (id 7, fix "git status", 1 of 2).
          const hint = hintDelay >= 0 ? ['', '', '7', 'git status', '1', '2'] : [];
          reply('PROMPT_RESULT', [fields[0], '0', '0', fields[3], '', 'DAEMON-PROMPT', '0', '', ...hint], delay);
        } else if (op === 'HINT_NEXT') reply('HINT_RESULT', [fields[0], '0', '0', '0', fields[4], hintIndex, '2', 'git stash', 'PROMPT-NEXT'], hintDelay);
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

async function withHintDaemon<T>(hintDelay: number, seen: string[], run: (directory: string) => Promise<T>, hintIndex = '2'): Promise<T> {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-hint-'));
  const { server, sockets } = promptDaemon(0, seen, hintDelay, hintIndex);
  try {
    await new Promise<void>((resolve, reject) => { server.once('error', reject); server.listen(join(directory, `flazsh-${process.getuid!()}.sock`), resolve); });
    return await run(directory);
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise<void>(resolve => server.close(() => resolve()));
    await rm(directory, { recursive: true, force: true });
  }
}

test('failure hint: PROMPT_RESULT sets the id and fix, observe clears both', () => withHintDaemon(0, [], async directory => {
  const result = await shell(`${init} flazsh pump; zmodload zsh/zselect; zselect -t 30; flazsh prompt 127; print -r -- "set id=$_FLAZSH_HINT_ID fix=$_FLAZSH_HINT_FIX"; flazsh observe "ls"; print -r -- "cleared id=$_FLAZSH_HINT_ID fix=[$_FLAZSH_HINT_FIX]"`, directory);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /set id=7 fix=git status\n/);
  assert.match(result.stdout, /cleared id=0 fix=\[\]\n/);
}));

test('failure hint: hint-next advances to the next fix', () => withHintDaemon(0, [], async directory => {
  const result = await shell(`${init} flazsh pump; zmodload zsh/zselect; zselect -t 30; flazsh prompt 127; flazsh hint-next; print -r -- "rc=$? id=$_FLAZSH_HINT_ID fix=$_FLAZSH_HINT_FIX prompt=$_FLAZSH_PROMPT"`, directory);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /rc=0 id=7 fix=git stash prompt=PROMPT-NEXT\n/);
}));

test('failure hint: wrapping to the user\'s own text returns 2 and still carries candidate 1', () => withHintDaemon(0, [], async directory => {
  const result = await shell(`${init} flazsh pump; zmodload zsh/zselect; zselect -t 30; flazsh prompt 127; flazsh hint-next; print -r -- "rc=$? fix=$_FLAZSH_HINT_FIX prompt=$_FLAZSH_PROMPT"`, directory);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /rc=2 fix=git stash prompt=PROMPT-NEXT\n/);
}, '0'));

test('failure hint: a reply slower than 50 ms leaves the scalars alone', () => withHintDaemon(300, [], async directory => {
  const result = await shell(`${init} flazsh pump; zmodload zsh/zselect; zselect -t 30; flazsh prompt 127; flazsh hint-next; print -r -- "rc=$? id=$_FLAZSH_HINT_ID fix=$_FLAZSH_HINT_FIX"`, directory);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /rc=1 id=7 fix=git status\n/);
}));

test('failure hint: with no hint, hint-next sends nothing', async () => {
  const seen: string[] = [];
  await withHintDaemon(-1, seen, async directory => {
    const result = await shell(`${init} flazsh pump; zmodload zsh/zselect; zselect -t 30; flazsh prompt 0; flazsh hint-next; print -r -- "rc=$? id=$_FLAZSH_HINT_ID"`, directory);
    assert.equal(result.status, 0, result.stderr);
    assert.match(result.stdout, /rc=1 id=0\n/);
  });
  assert.ok(!seen.includes('HINT_NEXT'));
});

// A daemon that answers each EDIT with the suffix the test sets: the ghost text.
function editDaemon(suffix: { text: string }) {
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
        const fields: string[] = [];
        for (let at = 0; at < payload.length;) {
          const tab = payload.indexOf(9, at);
          const len = Number(payload.subarray(at, tab).toString());
          fields.push(payload.subarray(tab + 1, tab + 1 + len).toString());
          at = tab + 1 + len;
        }
        const reply = (name: string, values: string[]) => {
          const body = values.map(field).join('');
          socket.write(`${Buffer.byteLength(body)}\t${request}\t${name}\n${body}`);
        };
        if (op === 'HELLO') reply('HELLO_ACK', [fields[0], '0', '0', '0', '1', 'transport,prompt,suggest', '1']);
        // A prompt generation must exist before the module asks for suggestions.
        else if (op === 'PROMPT_CONTEXT') reply('PROMPT_RESULT', [fields[0], '0', '0', fields[3], '', 'DAEMON-PROMPT', '0', '']);
        // Field 5 is the ghost suffix; field 10 (context generation) is nonzero.
        else if (op === 'EDIT') reply('EDIT_RESULT', [fields[0], '0', fields[2], fields[3], '0', suffix.text, '0', '0', '0', '0', '1', '0']);
      }
    });
  });
  return { server, sockets };
}

async function withEditDaemon<T>(suffix: { text: string }, run: (directory: string) => Promise<T>): Promise<T> {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-gate-'));
  const { server, sockets } = editDaemon(suffix);
  try {
    await new Promise<void>((resolve, reject) => { server.once('error', reject); server.listen(join(directory, `flazsh-${process.getuid!()}.sock`), resolve); });
    return await run(directory);
  } finally {
    for (const socket of sockets) socket.destroy();
    await new Promise<void>(resolve => server.close(() => resolve()));
    await rm(directory, { recursive: true, force: true });
  }
}

// Types BUFFER, has the daemon answer with `suffix`, and returns what POSTDISPLAY shows.
async function ghost(directory: string, state: { text: string }, setup: string, typed: string, suffix: string): Promise<string> {
  state.text = suffix;
  const script = `${init} ${setup} cd '${directory}'; BUFFER='${typed}'; CURSOR=\${#BUFFER}; KEYMAP=main; _FLAZSH_SUGGEST_ACTIVE=1; zmodload zsh/zselect; flazsh pump; zselect -t 30; flazsh prompt 0; zselect -t 10; flazsh pump; flazsh edit; for i in {1..40}; do flazsh pump; zselect -t 5; [[ -n $POSTDISPLAY ]] && break; done; print -r -- "post=<$POSTDISPLAY>"`;
  const result = await shell(script, directory);
  assert.equal(result.status, 0, result.stderr);
  const match = /post=<(.*)>\n/.exec(result.stdout);
  assert.ok(match, result.stdout);
  return match[1];
}

test('suggest gate: a name that resolves nowhere is never suggested', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'exi', 'tr'), '');
  });
});

test('suggest gate: the same name is suggested once an alias names it', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, 'alias exitr=exit;', 'exi', 'tr'), 'tr');
  });
});

test('suggest gate: a builtin is suggested', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'exi', 't'), 't');
  });
});

test('suggest gate: a path is suggested only when it is an existing executable', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    await writeFile(join(directory, 'x'), '#!/bin/sh\n');
    await chmod(join(directory, 'x'), 0o755);
    await writeFile(join(directory, 'y'), 'not a program\n');
    assert.equal(await ghost(directory, state, '', './', 'x'), 'x');
    assert.equal(await ghost(directory, state, '', './', 'y'), '');
  });
});

test('suggest gate: a later list part that does not resolve hides the suggestion', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'cd /tmp && gti', ' status'), '');
    assert.equal(await ghost(directory, state, '', 'FOO=1 git', ' status'), ' status');
  });
});

test('suggest gate: a precommand checks the plain word after it', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'sudo', ' gti'), '');
  });
});

test('suggest gate: the options of a wrapper are skipped to reach the program', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'sudo -u root', ' gti'), '');
    assert.equal(await ghost(directory, state, '', 'sudo -u root git', ' status'), ' status');
    assert.equal(await ghost(directory, state, '', 'timeout 5', ' gti'), '');
  });
});

test('suggest gate: a wrapper option the table does not know judges nothing', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'sudo -Q', ' gti'), ' gti');
  });
});

test('suggest gate: a quoted head naming an unknown command is hidden', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', '"flazshnope', ' work"'), '');
  });
});

test('suggest gate: a command hashed with hash name=path is known', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    await writeFile(join(directory, 'mytool'), '#!/bin/sh\n');
    await chmod(join(directory, 'mytool'), 0o755);
    assert.equal(await ghost(directory, state, `hash mytool=${directory}/mytool;`, 'myt', 'ool'), 'ool');
    assert.equal(await ghost(directory, state, '', 'myt', 'ool'), '');
  });
});

test('suggest gate: syntax it does not parse is shown, not hidden', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', '(gti', ' status'), ' status');
    assert.equal(await ghost(directory, state, '', '{ gti', ' status'), ' status');
  });
});

test('suggest gate: a quoted assignment with spaces is shown', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'FOO="a b" gti', ' status'), ' status');
  });
});

test('suggest gate: a non-ASCII name is shown', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', 'caf', '\u00e9 status'), '\u00e9 status');
  });
});

test('suggest gate: an expansion in the head passes', () => {
  const state = { text: '' };
  return withEditDaemon(state, async directory => {
    assert.equal(await ghost(directory, state, '', '$EDITOR', ' file'), ' file');
  });
});
