const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const {spawn} = require('node:child_process');

// #2814: Node emits both `error` and `close` when a child cannot start, so the
// handler must answer once. Runs in a child process because the failure being
// pinned is an uncaught exception that kills the whole server.
const SERVER = `
  const express = require(${JSON.stringify(require.resolve('express'))});
  const router = require(${JSON.stringify(path.join(__dirname, '../dist/dashboard'))}).default;
  const app = express();
  app.get('/alive', (_req, res) => res.send('yes'));
  app.use(router);
  const server = app.listen(0, '127.0.0.1', () => console.log('PORT=' + server.address().port));
`;

async function fixture(t, cli) {
  const cwd = fs.mkdtempSync(path.join(os.tmpdir(), 'resume-upload-'));
  const tmp = path.join(cwd, 'tmp');
  fs.mkdirSync(tmp);
  if (cli) {
    fs.mkdirSync(path.join(cwd, 'target/release'), {recursive: true});
    fs.writeFileSync(path.join(cwd, 'target/release/augmentagent'), cli, {mode: 0o755});
  }
  const child = spawn(process.execPath, ['-e', SERVER], {
    cwd,
    env: {...process.env, TMPDIR: tmp, AUGMENTAGENT_API_KEY: 'synthetic-key'},
  });
  let output = '';
  child.stderr.on('data', d => (output += d));
  const port = await new Promise((resolve, reject) => {
    child.stdout.on('data', d => {
      output += d;
      const match = output.match(/PORT=(\d+)/);
      if (match) resolve(match[1]);
    });
    child.once('exit', code => reject(Error(`server exited ${code}: ${output}`)));
  });
  t.after(() => {
    child.kill('SIGKILL');
    fs.rmSync(cwd, {recursive: true, force: true});
  });
  const upload = async () => {
    const form = new FormData();
    form.append('resume', new Blob(['synthetic resume']), 'resume.txt');
    const response = await fetch(`http://127.0.0.1:${port}/api/resume`, {
      method: 'POST', headers: {Authorization: 'Bearer synthetic-key'}, body: form,
    });
    return {status: response.status, body: await response.json()};
  };
  const alive = () => fetch(`http://127.0.0.1:${port}/alive`).then(r => r.text());
  const staged = () => fs.readdirSync(tmp, {recursive: true}).filter(f => /resume-.*\.txt$/.test(f));
  return {upload, alive, staged, output: () => output};
}

test('a missing CLI answers one 500, removes the upload and leaves the server running', async t => {
  const f = await fixture(t);
  const {status, body} = await f.upload();
  assert.equal(status, 500);
  assert.equal(body.ok, false);
  assert.match(body.error, /could not start the augmentagent CLI/);
  assert.equal(await f.alive(), 'yes', f.output());
  assert.deepEqual(f.staged(), []);
  assert.equal((await f.upload()).status, 500);
});

test('a CLI that fails still reports its exit code', async t => {
  const f = await fixture(t, '#!/bin/sh\necho broken >&2\nexit 3\n');
  const {status, body} = await f.upload();
  assert.equal(status, 500);
  assert.equal(body.code, 3);
  assert.match(body.stderr, /broken/);
  assert.deepEqual(f.staged(), []);
});

test('a successful ingest returns the wrote line', async t => {
  const f = await fixture(t, '#!/bin/sh\necho "wrote: about/me.md"\n');
  const {status, body} = await f.upload();
  assert.equal(status, 200);
  assert.equal(body.wrote, 'wrote: about/me.md');
});
