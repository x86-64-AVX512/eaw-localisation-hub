import assert from 'node:assert/strict';
import { execFile, execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import fs from 'node:fs/promises';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { gzipSync } from 'node:zlib';

const execFileAsync = promisify(execFile);
import { WebSocket } from 'ws';
import { decryptBackup, isEncryptedBackup } from '../packages/shared/src/backup-crypto.mts';
import { DISPLAY_VERSION, PROTOCOL_VERSION } from '../packages/shared/src/constants.mts';
import { createReviewDocument } from '../apps/review/src/review-document.ts';
import { variantTexts } from '../apps/review/src/document-variants.ts';

const projectRoot = fileURLToPath(new URL('../', import.meta.url));
const agentName = process.platform === 'win32' ? 'eaw-agent.exe' : 'eaw-agent';
const cliName = process.platform === 'win32' ? 'eaw-hub.exe' : 'eaw-hub';
const agentExe =
  process.env.EAW_AGENT_EXE ||
  ['release', 'debug'].map((profile) => path.join(projectRoot, 'rust', 'target', profile, agentName)).find(existsSync);
const cliExe =
  process.env.EAW_HUB_CLI_EXE ||
  ['release', 'debug'].map((profile) => path.join(projectRoot, 'rust', 'target', profile, cliName)).find(existsSync);
const reviewHostExe = process.env.EAW_REVIEW_HOST_EXE;
const reviewWebIndex = path.join(projectRoot, 'apps', 'agent', 'review-web', 'index.html');

const nativeAgentOnly = {
  skip: !agentExe
    ? 'Build with cargo build --manifest-path rust/Cargo.toml --release --bin eaw-agent'
    : !existsSync(reviewWebIndex)
      ? 'Build review-web with node scripts/build-review-web.mjs'
      : false,
};

async function freePort() {
  const server = net.createServer();
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port } = server.address();
  await new Promise((resolve) => server.close(resolve));
  return port;
}

function requestJson(port, method, route, { token = '', body } = {}) {
  return new Promise((resolve, reject) => {
    const payload = body === undefined ? null : JSON.stringify(body);
    const headers = {};
    if (token) headers.Authorization = `Bearer ${token}`;
    if (payload !== null) {
      headers['Content-Type'] = 'application/json';
      headers['Content-Length'] = Buffer.byteLength(payload);
    }
    const req = http.request({ host: '127.0.0.1', port, method, path: route, headers }, (res) => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', (chunk) => {
        data += chunk;
      });
      res.on('end', () => {
        let parsed = null;
        try {
          parsed = data ? JSON.parse(data) : null;
        } catch {
          parsed = data;
        }
        resolve({ status: res.statusCode, headers: res.headers, body: parsed, raw: data });
      });
    });
    req.on('error', reject);
    if (payload !== null) req.write(payload);
    req.end();
  });
}

async function waitUntil(predicate, description, timeout = 12_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await delay(30);
  }
  throw new Error(`Timed out waiting for ${description}`);
}

async function waitForOutput(child, pattern, timeout = 12_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (pattern.test(child.output)) return;
    if (child.exitCode !== null) {
      throw new Error(`Process exited early (${child.exitCode}):\n${child.output}`);
    }
    await delay(25);
  }
  throw new Error(`Timed out waiting for ${pattern}:\n${child.output}`);
}

async function stopProcess(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  child.kill('SIGTERM');
  await Promise.race([once(child, 'exit'), delay(2500)]);
  if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
}

async function startAuthenticatedServer(dataDirectory) {
  let lastError;
  for (let attempt = 0; attempt < 5; attempt += 1) {
    const port = await freePort();
    const server = spawn(
      process.execPath,
      ['apps/server/src/main.mjs', '--port', String(port), '--data', dataDirectory, '--auth', 'required'],
      { cwd: projectRoot, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true },
    );
    server.output = '';
    for (const stream of [server.stdout, server.stderr]) {
      stream.setEncoding('utf8');
      stream.on('data', (chunk) => {
        server.output += chunk;
      });
    }
    try {
      await waitForOutput(server, /\[server\] listening/u, 4000);
      await waitUntil(async () => {
        try {
          const res = await requestJson(port, 'GET', '/health');
          return res.status === 200 && res.body?.ok === true;
        } catch {
          return false;
        }
      }, 'server health');
      return { server, port };
    } catch (error) {
      lastError = error;
      const retryable = /listen (?:EACCES|EADDRINUSE)/u.test(server.output);
      await stopProcess(server);
      if (!retryable) throw error;
    }
  }
  throw lastError;
}

async function startFixture(t, label, initialText) {
  const tempRoot = await fs.realpath(os.tmpdir());
  const root = await fs.mkdtemp(path.join(tempRoot, `eaw-native-agent-${label}-`));
  const repo = path.join(root, 'repo');
  const state = path.join(root, 'state');
  const data = path.join(root, 'server');
  const relative = 'localisation/russian/native_agent_l_russian.yml';
  const file = path.join(repo, relative);
  await fs.mkdir(path.dirname(file), { recursive: true });
  await fs.writeFile(file, `\uFEFF${initialText}`, 'utf8');
  const git = (...args) => execFileSync('git', args, { cwd: repo, windowsHide: true, stdio: 'pipe' });
  git('init', '-b', 'main');
  git('config', 'user.name', 'Native Test');
  git('config', 'user.email', 'native@example.invalid');
  git('config', 'core.autocrlf', 'false');
  git('add', '.');
  git('commit', '-m', 'Initial');

  let server;
  let agent;
  const extraChildren = [];
  t.after(async () => {
    for (const child of extraChildren) await stopProcess(child);
    await stopProcess(agent);
    await stopProcess(server);
    assert.equal(path.dirname(await fs.realpath(root)), tempRoot);
    await fs.rm(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 150 });
  });

  let port;
  ({ server, port } = await startAuthenticatedServer(data));
  const inviteCode = (await fs.readFile(path.join(data, 'bootstrap-invite.txt'), 'utf8')).trim();
  const redeemed = await requestJson(port, 'POST', '/api/auth/redeem', {
    body: { inviteCode, displayName: 'Native Tester', password: 'Native-test-password-2026!' },
  });
  assert.equal(redeemed.status, 201, redeemed.raw);

  agent = spawn(
    agentExe,
    ['--server', `ws://127.0.0.1:${port}`, '--repo', repo, '--state', state, '--user', 'Native Tester'],
    {
      cwd: projectRoot,
      env: { ...process.env, EAW_HUB_TOKEN: redeemed.body.token },
      stdio: ['ignore', 'pipe', 'pipe'],
      windowsHide: true,
    },
  );
  agent.output = '';
  for (const stream of [agent.stdout, agent.stderr]) {
    stream.setEncoding('utf8');
    stream.on('data', (chunk) => {
      agent.output += chunk;
    });
  }
  await waitForOutput(agent, /review application: ready/u, 12_000);
  const discovery = JSON.parse(await fs.readFile(path.join(state, 'review-session.json'), 'utf8'));
  const agentPort = Number(new URL(discovery.origin).port);
  await waitUntil(async () => {
    const access = await requestJson(agentPort, 'GET', '/api/review-access', { token: discovery.token });
    return access.status === 200 && access.body?.allowed === true;
  }, 'agent account sync');

  return {
    root,
    repo,
    state,
    data,
    relative,
    file,
    serverPort: port,
    hubToken: redeemed.body.token,
    discovery,
    agent,
    agentPort,
    extraChildren,
  };
}

test(
  'native eaw-agent interoperates end-to-end with the Node server, Review CRDT, legacy edit/snapshot, and CLI',
  { ...nativeAgentOnly, timeout: 45_000 },
  async (t) => {
    const initial = 'l_russian:\n KEY:0 "А😀"\n';
    const fixture = await startFixture(t, 'e2e', initial);

    // 1. Static Review bundle served with strict CSP (`frame-src 'self'`).
    const indexRes = await requestJson(fixture.agentPort, 'GET', '/');
    assert.equal(indexRes.status, 200);
    assert.match(String(indexRes.headers['content-security-policy'] ?? ''), /frame-src 'self'/u);

    // 2. Real Review CRDT client connects over `/review-socket` and syncs emoji edit to disk.
    const socket = new WebSocket(
      `${fixture.discovery.origin.replace('http:', 'ws:')}/review-socket?token=${fixture.discovery.token}`,
      { origin: fixture.discovery.origin },
    );
    t.after(() => socket.terminate());
    let ready = false;
    let variants = null;
    const reviewDoc = createReviewDocument({
      send(message) {
        socket.send(JSON.stringify(message));
      },
      onText() {},
    });
    t.after(() => reviewDoc.dispose());
    socket.on('message', (raw) => {
      const message = JSON.parse(raw.toString('utf8'));
      if (message.type === 'documentSync' || message.type === 'documentUpdate') reviewDoc.receive(message);
      if (message.type === 'documentVariants') {
        variants = variantTexts(variants, message, reviewDoc.text());
      }
      if (message.type === 'documentReady') ready = true;
    });
    await once(socket, 'open');
    socket.send(
      JSON.stringify({
        type: 'open',
        path: fixture.file,
        crdt: 'yjs-v1',
        textBase64: Buffer.from(initial, 'utf8').toString('base64'),
      }),
    );
    await waitUntil(() => ready, 'Review documentReady');
    assert.equal(reviewDoc.text(), initial);

    const emojiUtf16 = initial.indexOf('😀');
    reviewDoc.commit('l_russian:\n KEY:0 "АЯ😀"\n', [{ rangeOffset: emojiUtf16, rangeLength: 0, text: 'Я' }]);
    await waitUntil(async () => (await fs.readFile(fixture.file, 'utf8')).includes('АЯ😀'), 'CRDT edit on disk');

    // 3. Legacy `edit` and `snapshot` commands update CRDT and materialise through the real server.
    const current = reviewDoc.text();
    const emojiByte = Buffer.byteLength(current.slice(0, current.indexOf('😀')), 'utf8');
    socket.send(
      JSON.stringify({
        type: 'edit',
        path: fixture.file,
        positionByte: emojiByte,
        deleteBytes: 0,
        insertBase64: Buffer.from('!', 'utf8').toString('base64'),
      }),
    );
    await waitUntil(async () => (await fs.readFile(fixture.file, 'utf8')).includes('АЯ!😀'), 'legacy edit on disk');

    const snapped = 'l_russian:\n KEY:0 "Финал😀"\n';
    socket.send(
      JSON.stringify({
        type: 'snapshot',
        path: fixture.file,
        textBase64: Buffer.from(snapped, 'utf8').toString('base64'),
      }),
    );
    await waitUntil(
      async () => (await fs.readFile(fixture.file, 'utf8')).includes('Финал😀'),
      'legacy snapshot on disk',
    );

    // 4. Native CLI (`eaw-hub.exe` or HTTP fallback) runs `preview` -> `submit` against live Agent + Node server.
    const setMode = await requestJson(fixture.agentPort, 'PUT', '/api/cli/v1/settings', {
      token: fixture.discovery.token,
      body: { mode: 'write' },
    });
    assert.equal(setMode.status, 200, setMode.raw);
    const minted = await requestJson(fixture.agentPort, 'POST', '/api/cli/v1/grants', {
      token: fixture.discovery.token,
      body: { minutes: 15, label: 'Native E2E' },
    });
    assert.equal(minted.status, 200, minted.raw);
    const capability = minted.body.data.token;

    if (cliExe) {
      const runCli = async (args, input = '') => {
        const child = spawn(cliExe, [...args, '--json'], {
          cwd: projectRoot,
          env: { ...process.env, EAW_HUB_CLI_TOKEN: capability },
          windowsHide: true,
          signal: AbortSignal.timeout(15_000),
        });
        let stdout = '';
        let stderr = '';
        child.stdout.setEncoding('utf8').on('data', (chunk) => {
          stdout += chunk;
        });
        child.stderr.setEncoding('utf8').on('data', (chunk) => {
          stderr += chunk;
        });
        child.stdin.end(input, 'utf8');
        const [code] = await once(child, 'close');
        assert.equal(stderr, '');
        assert.equal(code, 0, stdout);
        const parsed = JSON.parse(stdout);
        assert.equal(parsed.ok, true, stdout);
        return parsed.data;
      };
      const preview = await runCli(
        ['suggestion', 'preview', '--file', fixture.relative, '--key', 'KEY', '--text-stdin'],
        'Предложение😀\n',
      );
      assert.equal(preview.diff.before, 'Финал😀');
      assert.equal(preview.diff.after, 'Предложение😀');
      const submitted = await runCli(['suggestion', 'submit', '--plan', preview.planId]);
      assert.equal(submitted.status, 'saved');
    } else {
      const preview = await requestJson(fixture.agentPort, 'POST', '/api/cli/v1/command', {
        token: capability,
        body: { command: 'preview', file: fixture.relative, key: 'KEY', text: 'Предложение😀' },
      });
      assert.equal(preview.status, 200, preview.raw);
      const submitted = await requestJson(fixture.agentPort, 'POST', '/api/cli/v1/command', {
        token: capability,
        body: { command: 'submit', plan: preview.body.data.planId },
      });
      assert.equal(submitted.status, 200, submitted.raw);
      assert.equal(submitted.body.data.status, 'saved');
    }

    // 5. Real draft ticket end-to-end against the live Node server (`archivedAt: ""`):
    // verify the native agent opens it writable (NOT read-only), seeds it, and accepts edits.
    const createdTicket = await requestJson(fixture.agentPort, 'POST', '/api/tickets', {
      token: fixture.discovery.token,
      body: { title: 'Live Draft Ticket', files: [fixture.relative] },
    });
    assert.equal(createdTicket.status, 200, createdTicket.raw);
    const liveTicket = createdTicket.body?.ticket;
    assert.ok(liveTicket?.id, createdTicket.raw);
    assert.equal(liveTicket.status, 'draft');
    assert.equal(liveTicket.archivedAt, '');

    const ticketSocket = new WebSocket(
      `${fixture.discovery.origin.replace('http:', 'ws:')}/review-socket?token=${fixture.discovery.token}`,
      { origin: fixture.discovery.origin },
    );
    t.after(() => ticketSocket.terminate());
    let ticketReady = false;
    let ticketError = '';
    const ticketDoc = createReviewDocument({
      send(message) {
        ticketSocket.send(JSON.stringify(message));
      },
      onText() {},
    });
    t.after(() => ticketDoc.dispose());
    ticketSocket.on('message', (raw) => {
      const msg = JSON.parse(String(raw));
      if (msg.type === 'documentSync' || msg.type === 'documentUpdate') ticketDoc.receive(msg);
      if (msg.type === 'documentReady') ticketReady = true;
      if (msg.type === 'error') ticketError = String(msg.message || 'error');
    });
    await once(ticketSocket, 'open');
    ticketSocket.send(
      JSON.stringify({
        type: 'open',
        path: fixture.file,
        ticketId: liveTicket.id,
        textBase64: '',
        crdt: 'yjs-v1',
      }),
    );
    await waitUntil(() => ticketReady, 'live draft ticket documentReady');
    assert.equal(ticketError, '');
    assert.equal(ticketDoc.text(), initial);
    const ticketEdited = 'l_russian:\n KEY:0 "ТикетПравка"\n';
    ticketSocket.send(
      JSON.stringify({
        type: 'snapshot',
        path: fixture.file,
        textBase64: Buffer.from(ticketEdited, 'utf8').toString('base64'),
      }),
    );
    await waitUntil(async () => {
      const snap = await requestJson(
        fixture.serverPort,
        'GET',
        `/api/tickets/${liveTicket.id}/snapshot?file=${encodeURIComponent(fixture.relative)}`,
        { token: fixture.hubToken },
      );
      if (snap.status !== 200) return false;
      const entry = snap.body?.files?.find((f) => f.path === fixture.relative);
      if (!entry?.ticketInitialised || !entry?.ticketTextBase64) return false;
      return Buffer.from(entry.ticketTextBase64, 'base64').toString('utf8') === ticketEdited;
    }, 'live draft ticket edit persisted on Node server');
    assert.equal(ticketError, '');

    // Verify graceful local shutdown endpoint rejects browser Origin and shuts down cleanly without Origin.
    const rejectedShutdown = await new Promise((resolve, reject) => {
      const req = http.request(
        {
          host: '127.0.0.1',
          port: fixture.agentPort,
          method: 'POST',
          path: '/api/shutdown',
          headers: {
            Authorization: `Bearer ${fixture.discovery.token}`,
            Origin: `http://127.0.0.1:${fixture.agentPort}`,
          },
        },
        (res) => {
          res.resume();
          resolve(res.statusCode);
        },
      );
      req.on('error', reject);
      req.end();
    });
    assert.equal(rejectedShutdown, 403);

    const agentExited = once(fixture.agent, 'exit').then(([code]) => code);
    const shutdown = await requestJson(fixture.agentPort, 'POST', '/api/shutdown', {
      token: fixture.discovery.token,
    });
    assert.equal(shutdown.status, 200, shutdown.raw);
    const exitCode = await Promise.race([
      agentExited,
      delay(10_000).then(() => {
        throw new Error('Timed out waiting for eaw-agent graceful shutdown');
      }),
    ]);
    assert.equal(exitCode, 0);
  },
);

test(
  'native eaw-agent serves real apps/review in real WebView2 (EaWReview.exe) and closes cleanly on session end',
  {
    skip:
      process.platform !== 'win32' || !agentExe || !existsSync(reviewWebIndex) || !reviewHostExe
        ? 'Set EAW_REVIEW_HOST_EXE on an interactive Windows desktop with built eaw-agent and review-web'
        : false,
    timeout: 45_000,
  },
  async (t) => {
    const initial = 'l_russian:\n WEBVIEW_KEY:0 "Проверка WebView2 😀"\n';
    const fixture = await startFixture(t, 'webview2', initial);

    const profileDir = path.join(fixture.root, 'webview-profile');
    const fragment = new URLSearchParams({
      token: fixture.discovery.token,
      path: fixture.file,
    });
    const reviewHost = spawn(reviewHostExe, [`${fixture.discovery.origin}/#${fragment}`], {
      cwd: projectRoot,
      env: { ...process.env, WEBVIEW2_USER_DATA_FOLDER: profileDir },
      stdio: 'ignore',
    });
    fixture.extraChildren.push(reviewHost);
    const exited = once(reviewHost, 'exit').then(([code]) => code);
    await once(reviewHost, 'spawn');

    // Wait until real apps/review inside WebView2 connects over `/review-socket`,
    // opens the document, and seeds the room on the real Node sync server.
    const docsDir = path.join(fixture.data, 'documents');
    await waitUntil(
      async () => {
        try {
          const entries = await fs.readdir(docsDir);
          return entries.length > 0;
        } catch {
          return false;
        }
      },
      'real Review in WebView2 opening and seeding document on Node server',
      25_000,
    );
    assert.equal(reviewHost.exitCode, null, 'EaWReview should still be running while session is active');

    // Revoke the Hub session on the real Node server:
    // Node server closes watchSession -> eaw-agent closes `/review-socket` with 4003
    // -> real apps/review posts `hub-session-ended` -> real EaWReview.exe exits with code 0.
    const logout = await requestJson(fixture.serverPort, 'POST', '/api/auth/logout', {
      token: fixture.hubToken,
      body: {},
    });
    assert.equal(logout.status, 200, logout.raw);

    const exitCode = await Promise.race([
      exited,
      delay(15_000).then(() => {
        throw new Error('Timed out waiting for real EaWReview.exe to close after Hub logout');
      }),
    ]);
    assert.equal(exitCode, 0);
  },
);

test(
  'native eaw-agent exposes client metadata and creates Node-compatible encrypted backups',
  { skip: !agentExe ? 'Build eaw-agent first' : false, timeout: 25_000 },
  async (t) => {
    const metadataRaw = execFileSync(agentExe, ['--client-metadata'], { encoding: 'utf8', windowsHide: true });
    const metadata = JSON.parse(metadataRaw);
    assert.equal(metadata.version, DISPLAY_VERSION);
    assert.equal(metadata.protocol, PROTOCOL_VERSION);

    const payload = gzipSync(
      Buffer.from(
        JSON.stringify({
          schema: 1,
          version: DISPLAY_VERSION,
          createdAt: '2026-09-01T00:00:00.000Z',
          files: [
            {
              path: 'events.json',
              dataBase64: Buffer.from('\u043f\u0440\u0438\u0432\u0435\u0442-\ud83d\ude00').toString('base64'),
            },
          ],
        }),
        'utf8',
      ),
    );
    const server = http.createServer((req, res) => {
      if (req.url === '/api/admin/backup' && req.headers.authorization === 'Bearer eaw_backup_native_test') {
        res.writeHead(200, { 'content-type': 'application/gzip' });
        res.end(payload);
        return;
      }
      if (req.url === '/api/admin/backup' && req.headers.authorization === 'Bearer eaw_backup_html_200') {
        res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
        res.end('<html><body>Proxy error</body></html>');
        return;
      }
      res.writeHead(401, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: 'Backup token required' }));
    });
    await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
    t.after(() => new Promise((resolve) => server.close(resolve)));
    const { port } = server.address();

    const tempDir = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-native-backup-'));
    t.after(() => fs.rm(tempDir, { recursive: true, force: true }));
    const outputFile = path.join(tempDir, 'backup.eawhub.enc');
    const passphrase = 'correct horse battery staple';
    const { stdout } = await execFileAsync(
      agentExe,
      ['backup', '--server', `http://127.0.0.1:${port}`, '--output', outputFile],
      {
        encoding: 'utf8',
        windowsHide: true,
        env: {
          ...process.env,
          EAW_HUB_ADMIN_TOKEN: 'eaw_backup_native_test',
          EAW_HUB_BACKUP_PASSPHRASE: passphrase,
        },
      },
    );
    const summary = JSON.parse(stdout);
    assert.equal(path.resolve(summary.backup), path.resolve(outputFile));
    const encrypted = await fs.readFile(outputFile);
    assert.equal(summary.bytes, encrypted.length);
    assert.equal(isEncryptedBackup(encrypted), true);
    const decrypted = await decryptBackup(encrypted, passphrase);
    assert.deepEqual(decrypted, payload);

    const htmlOutput = path.join(tempDir, 'html-200.eawhub.enc');
    await assert.rejects(
      execFileAsync(agentExe, ['backup', '--server', `http://127.0.0.1:${port}`, '--output', htmlOutput], {
        encoding: 'utf8',
        windowsHide: true,
        env: {
          ...process.env,
          EAW_HUB_ADMIN_TOKEN: 'eaw_backup_html_200',
          EAW_HUB_BACKUP_PASSPHRASE: passphrase,
        },
      }),
    );
    assert.equal(existsSync(htmlOutput), false);
  },
);
