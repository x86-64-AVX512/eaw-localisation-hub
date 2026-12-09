import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { EventEmitter, once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { WebSocketServer } from 'ws';
import { createReviewHostLauncher, publishReviewHostEndpoint } from '../apps/agent/src/review-host-launch.mjs';

test('endpoint proof uses the UTF-16LE launch contract verified by the Rust host', async (t) => {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-review-proof-'));
  t.after(() => fs.rmdir(directory));
  const retire = await publishReviewHostEndpoint(directory, { port: 3210, token: 'a'.repeat(43) });
  const file = path.join(directory, '3210.session');
  try {
    assert.deepEqual(await fs.readdir(directory), ['3210.session']);
    assert.equal(
      await fs.readFile(file, 'utf8'),
      `${process.pid} 98aecba3d0503a0ffe8fea7ddb5a902d4bad019d2f1e4ebd287f5a5898f24825\n`,
    );
  } finally {
    await retire();
  }
  await assert.rejects(fs.access(file), { code: 'ENOENT' });
});

function fixture(timeout) {
  const child = Object.assign(new EventEmitter(), { unref() {} });
  let id;
  const launcher = createReviewHostLauncher({
    timeout,
    start(_executable, [url]) {
      id = new URLSearchParams(new URL(url).hash.slice(1)).get('launch');
      return child;
    },
  });
  const opening = launcher.open(
    'EaWReview.exe',
    'http://127.0.0.1:12345',
    new URLSearchParams({ path: 'fixture.yml', readOnly: 'english' }),
  );
  return { child, id, launcher, opening };
}

test('delegating the English original waits for the window to load the file', async () => {
  const { child, id, launcher, opening } = fixture();
  let done = false;
  void opening.then(() => {
    done = true;
  });
  child.emit('exit', 0);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(done, false);
  assert.equal(launcher.report('unrelated launch', true), false);
  assert.equal(launcher.report(id, true), true);
  await opening;
  assert.equal(launcher.report(id, true), false);
});

test('an exit error, a failed page load and a missing acknowledgement all reject', async () => {
  const crashed = fixture();
  crashed.child.emit('exit', 4);
  await assert.rejects(crashed.opening, /Не удалось запустить/u);

  const failed = fixture();
  assert.equal(failed.launcher.report(failed.id, false), true);
  await assert.rejects(failed.opening, /не загрузился/u);

  const timedOut = fixture(10);
  await assert.rejects(timedOut.opening, /не подтвердил/u);
  assert.equal(timedOut.launcher.report(timedOut.id, true), false);
});

const nativeHost = process.env.EAW_REVIEW_HOST_EXE;
test(
  'native Review isolates document requests and forwards the English original in real WebView2',
  {
    skip:
      process.platform !== 'win32' || !nativeHost ? 'Set EAW_REVIEW_HOST_EXE on an interactive Windows desktop' : false,
    timeout: 30_000,
  },
  async (t) => {
    const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-native-review-'));
    const children = [];
    const marks = new Set();
    const foreignRequests = [];
    let retire;
    let action = 'block-foreign';
    const forbiddenFrame = '<script>parent.postMessage("forbidden-frame-rendered", "*")</script>';
    const foreign = http.createServer((request, response) => {
      foreignRequests.push(request.url);
      response.setHeader('Content-Type', 'text/html');
      response.end(forbiddenFrame);
    });
    const agent = http.createServer((request, response) => {
      const url = new URL(request.url, 'http://127.0.0.1');
      if (url.pathname === '/guard') {
        response.setHeader('Content-Type', 'text/html');
        return response.end(forbiddenFrame);
      }
      if (url.pathname !== '/') return response.end();
      response.setHeader('Content-Type', 'text/html; charset=utf-8');
      if (url.searchParams.has('open')) {
        // The Agent uses this directive. The first page also exercises the native guard alone.
        response.setHeader('Content-Security-Policy', "frame-src 'self'");
      }
      response.end(`<!doctype html><body><script>
        const doc = new URLSearchParams(location.hash.slice(1)).get('path');
        const socket = new WebSocket('ws://' + location.host + '/control');
        const mark = (id) => socket.send(id);
        socket.onopen = () => mark(doc + location.search);
        addEventListener('message', ({ data }) => {
          if (data === 'forbidden-frame-rendered') mark(data);
        });
        socket.onmessage = ({ data: state }) => {
          if (state === 'block-foreign' || state === 'block-revoked') {
            const origin = state === 'block-foreign' ? 'http://127.0.0.1:${foreign.address().port}' : '';
            const iframe = document.createElement('iframe');
            iframe.src = origin + '/guard?frame=1';
            document.body.append(iframe);
            if (origin) window.open(origin + '/popup');
            location.assign(origin + '/guard?top=1');
            setTimeout(() => mark(state + ':' + doc), 450);
          }
          if (state === 'check-deny') navigator.geolocation.getCurrentPosition(
            () => mark('geolocation-granted'), (error) => mark('geolocation-' + error.code),
          );
          if (state === 'close') chrome.webview.postMessage('hub-session-ended');
        };
      </script></body>`);
    });
    const sockets = new WebSocketServer({ server: agent });
    sockets.on('connection', (socket) => {
      socket.on('message', (message) => marks.add(message.toString('utf8')));
      socket.send(action);
    });
    function setAction(next) {
      action = next;
      for (const socket of sockets.clients) socket.send(action);
    }
    t.after(async () => {
      if (retire) await retire();
      for (const child of children) if (child.exitCode === null) child.kill();
      for (const socket of sockets.clients) socket.terminate();
      sockets.close();
      for (const server of [agent, foreign]) {
        server.closeAllConnections();
        await new Promise((resolve) => server.close(resolve));
      }
      const resolved = await fs.realpath(temporary);
      assert.equal(path.dirname(resolved), await fs.realpath(os.tmpdir()));
      await fs.rm(resolved, { recursive: true, maxRetries: 10, retryDelay: 200 });
    });
    for (const server of [foreign, agent]) {
      server.listen(0, '127.0.0.1');
      await once(server, 'listening');
    }
    const port = agent.address().port;
    const endpoint = { port, token: randomBytes(32).toString('base64url') };
    const directory = path.join(process.env.LOCALAPPDATA, 'EaWLocalisationHub', 'review-host');
    const record = path.join(directory, `${port}.session`);
    await assert.rejects(fs.access(record), { code: 'ENOENT' });
    retire = await publishReviewHostEndpoint(directory, endpoint);

    async function open(file, option) {
      const fragment = new URLSearchParams({ token: endpoint.token, path: file, [option]: 'english' });
      const child = spawn(nativeHost, [`http://127.0.0.1:${port}/#${fragment}`], {
        env: { ...process.env, WEBVIEW2_USER_DATA_FOLDER: path.join(temporary, 'Profile') },
        stdio: 'ignore',
      });
      children.push(child);
      const exited = new Promise((resolve) => child.once('exit', (code) => resolve(code)));
      await once(child, 'spawn');
      return { child, exited };
    }

    async function until(mark) {
      const deadline = Date.now() + 10_000;
      while (!marks.has(mark) && Date.now() < deadline) await delay(50);
      assert.ok(marks.has(mark), `Missing ${mark}, saw ${[...marks].join(', ')}`);
    }

    const first = await open('Первый.yml', 'readOnly');
    await until('Первый.yml');
    await until('block-foreign:Первый.yml');
    // WebView2 can send the initial frame request before either native handler can cancel it.
    assert.ok(
      foreignRequests.every((url) => url === '/guard?frame=1'),
      foreignRequests.join(', '),
    );
    assert.equal(marks.has('forbidden-frame-rendered'), false);
    setAction('check-deny');
    await until('geolocation-1');

    await fs.writeFile(record, `${process.pid} ${'0'.repeat(64)}\n`);
    setAction('block-revoked');
    await until('block-revoked:Первый.yml');
    assert.equal(marks.has('forbidden-frame-rendered'), false);

    setAction('idle');
    retire = await publishReviewHostEndpoint(directory, endpoint);
    const delegated = await open('Второй.yml', 'readonly');
    assert.equal(await delegated.exited, 0);
    await until('Второй.yml?open=1');
    assert.equal(first.child.exitCode, null);
    foreignRequests.length = 0;
    setAction('block-foreign');
    await until('block-foreign:Второй.yml');
    assert.deepEqual(foreignRequests, []);
    await retire();
    retire = undefined;
    setAction('close');
    assert.equal(await first.exited, 0);
  },
);
