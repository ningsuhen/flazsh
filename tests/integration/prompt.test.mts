import assert from 'node:assert/strict';
import { spawn, execFile, type ChildProcess } from 'node:child_process';
import { promisify } from 'node:util';
import { mkdir, mkdtemp, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { test } from 'node:test';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');

async function stop(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) return;
  await new Promise<void>(resolve => {
    child.once('exit', () => resolve());
    child.kill('SIGTERM');
  });
}

test('native system-zsh client receives the prompt from the same flazsh daemon', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'flazsh-prompt-ipc-'));
  const cwd = join(directory, '$(print FLAZSH_INJECTION_RAN)');
  await mkdir(cwd);
  // Fully watched repository coverage can become current; a negative directory
  // remains conservatively stale because an ancestor could become a repository.
  await promisify(execFile)('git',['-c','init.defaultBranch=main','init','--quiet',cwd]);
  const env = {
    ...process.env, TMPDIR: directory + '/',
    FLAZSH_LOCK: join(directory, 'daemon.lock'),
    FLAZSH_TEST_CWD: cwd, FLAZSH_TEST_MODULE_DIR: join(root, 'flazsh-module'),
    FLAZSH_SOCKET: join(directory, `flazsh-${process.getuid!()}.sock`),
  };
  const daemon = spawn(join(root, 'target/debug/flazsh'), [], { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let daemonLogs = '';
  daemon.stdout!.on('data', chunk => { daemonLogs += chunk; });
  daemon.stderr!.on('data', chunk => { daemonLogs += chunk; });
  try {
    let listening = false;
    for (let attempt = 0; attempt < 120; attempt++) {
      try { await stat(env.FLAZSH_SOCKET); listening = true; break; } catch { await delay(25); }
      assert.equal(daemon.exitCode, null, daemonLogs);
    }
    assert.ok(listening, daemonLogs);
    const original = await stat(env.FLAZSH_SOCKET);
    const duplicate = spawn(join(root, 'target/debug/flazsh'), [], { env, stdio: 'ignore' });
    const duplicateStatus = await new Promise<number | null>((resolve, reject) => {
      const timeout = setTimeout(() => { duplicate.kill('SIGKILL'); reject(new Error('duplicate daemon did not reject singleton lock')); }, 1500);
      duplicate.once('error', error => { clearTimeout(timeout); reject(error); });
      duplicate.once('close', status => { clearTimeout(timeout); resolve(status); });
    });
    assert.notEqual(duplicateStatus, 0);
    assert.equal((await stat(env.FLAZSH_SOCKET)).ino, original.ino, 'duplicate daemon must not unlink the live socket');
    const result = await new Promise<{status: number | null; stdout: string; stderr: string}>((resolve, reject) => {
      const child = spawn('/bin/zsh', ['-dfc', `
        module_path=("$FLAZSH_TEST_MODULE_DIR" $module_path)
        zmodload flazsh || exit 80
        zmodload zsh/zselect
        cd -- "$FLAZSH_TEST_CWD" || exit 81
        COLUMNS=200
        flazsh prompt 17 || exit 82
        repeat 100 {
          flazsh pump
          # Protocol: a stale (cached) result is not followed by a push; re-request.
          (( _FLAZSH_PROMPT_READY > 0 && _FLAZSH_PROMPT_STALE == 1 )) && { flazsh prompt 17 || exit 82; flazsh pump; }
          (( _FLAZSH_PROMPT_READY > 0 && _FLAZSH_PROMPT_STALE == 0 )) && break
          zselect -t 1
        }
        (( _FLAZSH_PROMPT_READY > 0 )) || exit 83
        (( _FLAZSH_PROMPT_STALE == 0 )) || exit 85
        [[ $_FLAZSH_RPROMPT == *17* ]] || exit 84
        setopt promptsubst
        print -r -- "$_FLAZSH_PROMPT"
        PROMPT='\u0024{_FLAZSH_PROMPT}'
        print -P -- "$PROMPT"
        print -r -- FLAZSH_PROMPT_IPC_OK
      `], { env, stdio: ['ignore', 'pipe', 'pipe'] });
      let stdout = '', stderr = '';
      const timeout = setTimeout(() => { child.kill('SIGKILL'); reject(new Error('prompt client blocked')); }, 3000);
      child.stdout.on('data', chunk => { stdout += chunk; });
      child.stderr.on('data', chunk => { stderr += chunk; });
      child.once('error', error => { clearTimeout(timeout); reject(error); });
      child.once('close', status => { clearTimeout(timeout); resolve({status, stdout, stderr}); });
    });
    assert.equal(result.status, 0, result.stderr + daemonLogs);
    assert.match(result.stdout, /FLAZSH_PROMPT_IPC_OK/);
    assert.match(result.stdout, /\$\(print FLAZSH_INJECTION_RAN\)/);
    assert.ok(!result.stdout.split('\n').includes('FLAZSH_INJECTION_RAN'), 'prompt text must not execute substitutions');
  } finally {
    await stop(daemon);
    await rm(directory, {recursive: true, force: true});
  }
});
