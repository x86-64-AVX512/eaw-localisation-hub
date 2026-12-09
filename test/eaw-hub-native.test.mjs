import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync } from 'node:fs';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { WebSocketServer } from 'ws';
import * as Y from 'yjs';
import { createCliApi } from '../apps/agent/src/cli-api.mjs';
import { CLI_ROUTE, CLI_UUID } from '../apps/agent/src/cli-protocol.mjs';
import { PROTOCOL_VERSION } from '../packages/shared/src/constants.mts';

const root = fileURLToPath(new URL('../', import.meta.url));
const name = process.platform === 'win32' ? 'eaw-hub.exe' : 'eaw-hub';
const binary =
  process.env.EAW_HUB_CLI_EXE ||
  ['release', 'debug'].map((profile) => path.join(root, 'rust', 'target', profile, name)).find(existsSync);
const nativeOnly = { skip: !binary && 'Build with cargo build --manifest-path rust/Cargo.toml --release' };

async function invoke(exe, args, { token = '', input = '', env } = {}) {
  const child = spawn(exe, args, {
    cwd: root,
    env: { ...process.env, EAW_HUB_CLI_TOKEN: token, ...env },
    windowsHide: true,
    signal: AbortSignal.timeout(10_000),
  });
  let stdout = '';
  let stderr = '';
  child.stdout.setEncoding('utf8').on('data', (chunk) => (stdout += chunk));
  child.stderr.setEncoding('utf8').on('data', (chunk) => (stderr += chunk));
  child.stdin.on('error', (error) => {
    if (error.code !== 'EPIPE') child.emit('error', error);
  });
  child.stdin.end(input);
  const [code, signal] = await once(child, 'close');
  assert.equal(signal, null);
  return { code, stdout, stderr };
}

const run = (args, options) => invoke(binary, args, options);
const runJs = (args, options) => invoke(process.execPath, ['apps/agent/src/cli.mjs', ...args], options);

function readEnvelope({ code, stdout, stderr }, ok = true) {
  assert.equal(stderr, '');
  assert.equal(code, ok ? 0 : 1, stdout);
  const result = JSON.parse(stdout);
  assert.equal(result.ok, ok);
  assert.equal(stdout, `${JSON.stringify(result)}\n`);
  return ok ? result.data : result.error;
}

async function createFixture(t) {
  const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-native-cli-'));
  const repo = path.join(temporary, 'repo');
  const file = 'localisation/english/native_l_english.yml';
  const source = 'l_english:\n NATIVE_KEY:0 "First"\n';
  await fs.mkdir(path.dirname(path.join(repo, file)), { recursive: true });
  await fs.writeFile(path.join(repo, file), source);
  const git = (...args) => execFileSync('git', args, { cwd: repo, windowsHide: true, stdio: 'pipe' });
  git('init', '-b', 'main');
  git('add', '.');
  git('-c', 'user.name=Test', '-c', 'user.email=test@example.invalid', 'commit', '-m', 'Initial');

  const identity = { id: 'alice', displayName: 'Алиса', roles: ['translator'], avatarBase64: '' };
  const fixture = { temporary, file, writes: [], posts: 0, redirected: 0, fault: '' };
  const hub = {
    identity,
    reviewAccess: 'allowed',
    sessionRevision: 1,
    options: { repo, workspace: 'main', server: '', token: 'test-hub-token' },
    requireReviewAccess: async () => {},
    ensureCliServerSupport: async () => true,
    async ticketRequest(route) {
      assert.equal(route, '/api/tickets?archived=1');
      return { tickets: [{ title: 'Первый' }, { title: 'Второй' }] };
    },
  };
  const api = await createCliApi(hub, temporary);
  const server = http.createServer(async (request, response) => {
    const url = new URL(request.url, 'http://127.0.0.1');
    const owner = url.pathname.endsWith('/owner');
    const command = url.pathname.endsWith('/command');
    if (url.pathname === '/redirected') fixture.redirected++;
    if (command) fixture.posts++;
    if ((owner && fixture.fault === 'owner redirect') || (command && fixture.fault === 'command redirect')) {
      response.writeHead(307, { Location: '/redirected' }).end();
      return;
    }
    if (owner && fixture.fault === 'owner proof') {
      const writeHead = response.writeHead.bind(response);
      response.writeHead = (status) => writeHead(status, { 'X-EaW-CLI-Owner': '0'.repeat(64) });
    }
    if (command && fixture.fault === 'drop command response') response.end = () => response.destroy();
    const bearer = request.headers.authorization?.replace(/^Bearer /u, '') ?? '';
    const handled = await api.handle(request, response, url, {
      port: server.address().port,
      bearer,
      reviewAuthorised: () => bearer === 'test-review-token',
      async readJsonBody(body) {
        const chunks = [];
        for await (const chunk of body) chunks.push(chunk);
        return JSON.parse(Buffer.concat(chunks).toString('utf8'));
      },
      secureHeaders: (res, contentType) => res.setHeader('Content-Type', contentType),
    });
    if (!handled) response.writeHead(404).end();
  });
  const sockets = new WebSocketServer({ server });
  const document = new Y.Doc();
  document.getText('content').insert(0, source);
  const update = Y.encodeStateAsUpdate(document);
  sockets.on('connection', (socket, request) => {
    const url = new URL(request.url, 'http://127.0.0.1');
    const writing = url.searchParams.get('automation') === 'write';
    socket.send(update, { binary: true });
    socket.send(
      JSON.stringify({
        type: 'synced',
        protocol: PROTOCOL_VERSION,
        version: '0.8.9-beta.6',
        documentId: url.searchParams.get('document'),
        canSeed: false,
        reservations: [],
        commentThreads: [],
        suggestions: [],
        history: [],
        historyHeadId: '',
        presences: [],
        directory: [],
        identity,
        automationReadOnly: !writing,
        automationWrites: writing,
        initialised: true,
      }),
    );
    socket.on('message', (raw) => {
      const payload = JSON.parse(raw.toString('utf8'));
      fixture.writes.push(payload);
      const { id, requestId } = payload;
      socket.send(JSON.stringify({ type: 'discussion-result', id, requestId, status: 'saved' }));
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const port = server.address().port;
  hub.options.server = `ws://127.0.0.1:${port}`;
  t.after(async () => {
    api.close();
    document.destroy();
    for (const socket of sockets.clients) socket.terminate();
    sockets.close();
    await new Promise((resolve) => server.close(resolve));
    await fs.rm(temporary, { recursive: true, force: true });
  });

  fixture.manage = async (method, route, body) => {
    const response = await fetch(`http://127.0.0.1:${port}${CLI_ROUTE}${route}`, {
      method,
      headers: { Authorization: 'Bearer test-review-token', 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    const result = await response.json();
    assert.equal(result.ok, true, JSON.stringify(result));
    return result.data;
  };
  await fixture.manage('PUT', 'settings', { mode: 'write' });
  fixture.grant = await fixture.manage('POST', 'grants', { minutes: 15, label: 'Native test' });
  return fixture;
}

test('native CLI matches the JS argument and output contract', nativeOnly, async () => {
  for (const args of [
    [],
    ['-h'],
    ['--help', '--json'],
    ['--help', '--unknown'],
    ['--help=false', '--json'],
    ['-😀', '--json'],
    ['--', '--json'],
    ['--json=true', 'status'],
    ['status', '--file', 'a', '--json'],
    ['search', '--key', '--json'],
    ['history', 'read', '--file=f'],
    ['ticket list', '--offset=-1', '--json'],
    ['suggestion', 'submit', '--plan', 'INVALID'],
    ['discusSion', 'list'],
    ['status', '--json'],
  ]) {
    assert.deepEqual(await run(args), await runJs(args), JSON.stringify(args));
  }
  const args = ['discussion', 'reply', '--file', 'f', '--kind', 'comment', '--id', 'id', '--text-stdin', '--json'];
  for (const input of [Buffer.from([0xc3, 0x28]), 'Я'.repeat(1025)]) {
    assert.deepEqual(await run(args, { input }), await runJs(args, { input }));
  }
});

test('native CLI authenticates and runs reads and writes through createCliApi', nativeOnly, async (t) => {
  const fixture = await createFixture(t);
  const { token } = fixture.grant;
  const tokenFile = path.join(fixture.temporary, 'CLI token.txt');
  await fs.writeFile(tokenFile, `\uFEFF ${token}\r\n`);
  const statusArgs = ['status', '--token-file', tokenFile];
  const options = { token: 'invalid' }; // The file takes precedence over the environment.
  assert.deepEqual(await run(statusArgs, options), await runJs(statusArgs, options));
  assert.equal(readEnvelope(await run([...statusArgs, '--json'], options)).user, 'Алиса');
  const proxy = 'http://127.0.0.1:1';
  const env = { HTTP_PROXY: proxy, HTTPS_PROXY: proxy, ALL_PROXY: proxy, NO_PROXY: '' };
  const tickets = await run(['ticket', 'list', '--offset', '1', '--limit=1', '--json'], { token, env });
  assert.deepEqual(readEnvelope(tickets), { items: [{ title: 'Второй' }], total: 2, nextOffset: null });

  const file = ['--file', fixture.file];
  const key = ['--key', 'NATIVE_KEY'];
  const read = readEnvelope(await run(['read', ...file, ...key, '--json'], { token }));
  assert.equal(read.text, 'First');
  const preview = readEnvelope(
    await run(['suggestion', 'preview', ...file, ...key, '--text-stdin', '--json'], { token, input: 'Новый 😀\r\n' }),
  );
  assert.deepEqual(preview.diff, { before: 'First', after: 'Новый 😀' });
  const submit = readEnvelope(await run(['suggestion', 'submit', '--plan', preview.planId, '--json'], { token }));
  assert.equal(submit.status, 'saved');
  assert.equal(submit.requestId, preview.planId);
  assert.equal(fixture.writes.at(-1).replacementText, 'Новый 😀');

  const write = [...file, ...key, '--revision', read.revision, '--text-stdin', '--json'];
  const comment = readEnvelope(await run(['discussion', 'create', ...write], { token, input: 'Комментарий\r\n' }));
  assert.equal(comment.status, 'saved');
  assert.match(comment.requestId, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/u);
  assert.equal(fixture.writes.at(-1).body, 'Комментарий\r\n');
  const noteFile = path.join(fixture.temporary, 'Текст.txt');
  await fs.writeFile(noteFile, 'Ответ\n');
  const requestId = '12345678-9abc-4def-8123-456789abcdef';
  const replyArgs = [
    'discussion',
    'reply',
    ...file,
    '--kind',
    'comment',
    '--id',
    comment.id,
    '--request-id',
    requestId,
    '--text-file',
    noteFile,
    '--json',
  ];
  const reply = readEnvelope(await run(replyArgs, { token }));
  assert.equal(reply.requestId, requestId);
  assert.equal(fixture.writes.at(-1).body, 'Ответ\n');

  const reserve = readEnvelope(await run(['reservation', 'create', ...write], { token, input: 'Заметка\n' }));
  assert.match(reserve.requestId, CLI_UUID);
  assert.equal(fixture.writes.at(-1).comment, 'Заметка');
  const lastWrite = fixture.writes.length;
  fixture.fault = 'drop command response';
  const uncertain = readEnvelope(await run(replyArgs, { token }), false);
  assert.deepEqual(uncertain, {
    code: 'OUTCOME_UNKNOWN',
    message: 'Write not confirmed. Retry the same command with the same ID.',
    requestId,
  });
  assert.equal(fixture.writes.length, lastWrite + 1);
  assert.equal(fixture.writes.at(-1).requestId, requestId);
  assert.deepEqual(await run(['status'], { token }), {
    code: 1,
    stdout: '',
    stderr: 'AGENT_UNAVAILABLE: Desktop Agent did not complete the request.\n',
  });
  fixture.fault = 'command redirect';
  assert.deepEqual(
    readEnvelope(await run(['suggestion', 'submit', '--plan', preview.planId, '--json'], { token }), false),
    { ...uncertain, requestId: preview.planId },
  );
  assert.equal(fixture.redirected, 0);

  fixture.fault = '';
  await fixture.manage('PUT', 'settings', { mode: 'read' });
  assert.deepEqual(readEnvelope(await run(replyArgs, { token }), false), {
    code: 'READ_ONLY',
    message: 'This CLI grant is read-only.',
    requestId,
  });
  const plainReply = replyArgs.filter((arg) => arg !== '--json');
  assert.deepEqual(await run(plainReply, { token }), await runJs(plainReply, { token }));
});

test('native CLI withholds the bearer when the owner check fails', nativeOnly, async (t) => {
  const fixture = await createFixture(t);
  const { id, token } = fixture.grant;
  const status = (credential) => run(['status', '--json'], { token: credential });
  const invalid = `${token.slice(0, -1)}${token.endsWith('A') ? 'B' : 'A'}`;
  assert.equal(readEnvelope(await status(invalid), false).code, 'GRANT_REQUIRED');

  fixture.fault = 'owner proof';
  assert.deepEqual(readEnvelope(await status(token), false), {
    code: 'GRANT_REQUIRED',
    message: 'The CLI grant is expired, revoked or belongs to another Agent.',
  });
  fixture.fault = 'owner redirect';
  assert.deepEqual(readEnvelope(await status(token), false), {
    code: 'AGENT_UNAVAILABLE',
    message: 'Desktop Agent is unavailable.',
  });
  fixture.fault = '';
  await fixture.manage('DELETE', 'grants', { id });
  assert.equal(readEnvelope(await status(token), false).code, 'GRANT_REQUIRED');
  await fixture.manage('PUT', 'settings', { mode: 'off' });
  assert.deepEqual(readEnvelope(await status(token), false), {
    code: 'CLI_DISABLED',
    message: 'Enable CLI access in Desktop Agent.',
  });
  assert.equal(fixture.posts, 0);
  assert.equal(fixture.redirected, 0);
});
