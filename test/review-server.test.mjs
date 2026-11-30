import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import http from 'node:http';
import { once } from 'node:events';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { WebSocket } from 'ws';
import { queueMaterialisation, startReviewServer } from '../apps/agent/src/review-server.mjs';
import { listenReviewEndpoint, loadReviewEndpoint } from '../apps/agent/src/review-endpoint.mts';
import { DiffCache } from '../apps/agent/src/diff-cache.mjs';

function waitForOpen(socket) {
  return new Promise((resolve, reject) => {
    socket.once('open', resolve);
    socket.once('error', reject);
  });
}

function waitForMessage(socket) {
  return new Promise((resolve, reject) => {
    socket.once('message', (data) => resolve(JSON.parse(data.toString('utf8'))));
    socket.once('error', reject);
  });
}

async function waitUntil(predicate, label, timeoutMilliseconds = 10_000) {
  const deadline = Date.now() + timeoutMilliseconds;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`Timed out waiting for ${label}`);
}

test('materialisation waits for an older write before saving a newer personal projection', async () => {
  const binding = { materialisationWrite: Promise.resolve() };
  const order = [];
  let releaseFirst;
  let signalFirst;
  const firstStarted = new Promise((resolve) => {
    signalFirst = resolve;
  });
  const firstDone = new Promise((resolve) => {
    releaseFirst = resolve;
  });
  const first = queueMaterialisation(binding, async () => {
    order.push('old-start');
    signalFirst();
    await firstDone;
    order.push('old-finish');
  });
  await firstStarted;
  const second = queueMaterialisation(binding, () => {
    order.push('new-finish');
  });
  assert.deepEqual(order, ['old-start']);
  releaseFirst();
  await Promise.all([first, second]);
  assert.deepEqual(order, ['old-start', 'old-finish', 'new-finish']);
});

async function reviewEndpointFixture(t) {
  const temp = await fs.realpath(os.tmpdir());
  const state = await fs.mkdtemp(path.join(temp, 'eaw-review-endpoint-'));
  t.after(async () => {
    assert.equal(path.dirname(await fs.realpath(state)), temp);
    await fs.rm(state, { recursive: true, force: true });
  });
  const options = { state, repo: state, workspace: 'test' };
  const endpointPath = path.join(state, 'review-endpoint.json');
  return { options, endpointPath };
}

async function readJsonFile(target) {
  return JSON.parse(await fs.readFile(target, 'utf8'));
}

test('review endpoint keeps its loopback port and capability across Agent restarts', async (t) => {
  const { options, endpointPath } = await reviewEndpointFixture(t);
  const first = await startReviewServer({}, options);
  let original;
  try {
    original = await readJsonFile(first.discoveryPath);
    await assert.rejects(async () => {
      const duplicate = await startReviewServer({}, options);
      await duplicate.close();
    }, /Desktop Agent is already running/u);
    assert.deepEqual(await readJsonFile(first.discoveryPath), original);
  } finally {
    await first.close();
  }
  const second = await startReviewServer({}, options);
  try {
    const current = await readJsonFile(second.discoveryPath);
    assert.equal(current.origin, original.origin);
    assert.equal(current.token, original.token);
    assert.match(current.token, /^[A-Za-z0-9_-]{43}$/u);
    assert.equal((await readJsonFile(endpointPath)).port, Number(new URL(current.origin).port));
  } finally {
    await second.close();
  }
});

test('review endpoint replaces a malformed persisted capability', async (t) => {
  const { options, endpointPath } = await reviewEndpointFixture(t);
  await fs.writeFile(endpointPath, JSON.stringify({ schema: 1, port: '49152', token: 'invalid' }));
  const review = await startReviewServer({}, options);
  try {
    const endpoint = await readJsonFile(endpointPath);
    assert.ok(endpoint.port > 0);
    assert.match(endpoint.token, /^[A-Za-z0-9_-]{43}$/u);
    assert.equal((await readJsonFile(review.discoveryPath)).origin, `http://127.0.0.1:${endpoint.port}`);
  } finally {
    await review.close();
  }
});

test('review endpoint relocates when another application owns the saved port', async (t) => {
  const { options, endpointPath } = await reviewEndpointFixture(t);
  const oldToken = 'A'.repeat(43);
  const probes = [];
  const occupant = http.createServer((request, response) => {
    probes.push(request.headers.authorization);
    response.writeHead(404).end();
  });
  occupant.listen(0, '127.0.0.1');
  await once(occupant, 'listening');
  try {
    const { port: oldPort } = occupant.address();
    await fs.writeFile(endpointPath, JSON.stringify({ schema: 1, port: oldPort, token: oldToken }));
    const warning = t.mock.method(console, 'warn', () => {});
    const review = await startReviewServer({}, options);
    let discovery;
    try {
      discovery = await readJsonFile(review.discoveryPath);
      const endpoint = await readJsonFile(endpointPath);
      assert.notEqual(endpoint.port, oldPort);
      assert.notEqual(endpoint.token, oldToken);
      assert.deepEqual(probes, [undefined]);
      assert.equal(discovery.origin, `http://127.0.0.1:${endpoint.port}`);
      assert.equal(discovery.token, endpoint.token);
      assert.match(warning.mock.calls[0].arguments[0], /browser storage.*old address/u);

      const checkAccess = (token) =>
        fetch(discovery.origin + '/api/review-access', {
          headers: { Authorization: `Bearer ${token}` },
        });
      assert.equal((await checkAccess(oldToken)).status, 403);
      assert.deepEqual(await (await checkAccess(endpoint.token)).json(), { allowed: true });
    } finally {
      await review.close();
    }
    const restarted = await startReviewServer({}, options);
    try {
      assert.deepEqual(await readJsonFile(restarted.discoveryPath), discovery);
      assert.equal(warning.mock.calls.length, 1);
    } finally {
      await restarted.close();
    }
  } finally {
    await new Promise((resolve) => occupant.close(resolve));
  }
});

test('review endpoint retries a reserved port using the OS-assigned port', async (t) => {
  const { options, endpointPath } = await reviewEndpointFixture(t);
  const saved = { schema: 1, port: 59637, token: 'A'.repeat(43) };
  await fs.writeFile(endpointPath, JSON.stringify(saved));
  const server = http.createServer();
  const listen = server.listen;
  const originalListeningHandlers = server.listeners('listening');
  const attempts = [];
  t.mock.method(server, 'listen', function (port, host) {
    attempts.push(port);
    if (port === saved.port) {
      queueMicrotask(() => server.emit('error', Object.assign(new Error('Port is reserved'), { code: 'EACCES' })));
      return server;
    }
    return listen.call(server, port, host);
  });
  try {
    await listenReviewEndpoint(server, await loadReviewEndpoint(options));
    assert.deepEqual(attempts, [saved.port, 0]);
    assert.equal((await readJsonFile(endpointPath)).port, server.address().port);
    assert.equal(server.listenerCount('error'), 0);
    assert.deepEqual(server.listeners('listening'), originalListeningHandlers);
  } finally {
    if (server.listening) await new Promise((resolve) => server.close(resolve));
  }
});

test('review server is loopback-bound, bearer-protected, origin-checked, and path-contained', async () => {
  const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-review-'));
  const repository = path.join(temporary, 'repository');
  const state = path.join(temporary, 'state');
  const tracked = path.join(repository, 'localisation', 'russian', 'review_l_russian.yml');
  const replaceEnglish = path.join(repository, 'localisation', 'replace', 'english', 'review_l_english.yml');
  await fs.mkdir(path.dirname(tracked), { recursive: true });
  await fs.mkdir(path.dirname(replaceEnglish), { recursive: true });
  await fs.writeFile(tracked, 'l_russian:\n REVIEW_KEY:0 "Review"\n', 'utf8');
  await fs.writeFile(replaceEnglish, 'l_english:\n REVIEW_KEY:0 "Review original"\n', 'utf8');
  const received = [];
  let canonicalText = 'l_russian:\n REVIEW_KEY:0 "Review"\n';
  const hub = {
    options: { repo: repository },
    workspaceBlocked: false,
    attachAuthenticatedClient(client) {
      this.client = client;
      client.send({ type: 'agentHello', user: 'Reviewer', workspace: 'test', color: '#abcdef' });
      return true;
    },
    receiveClientMessage(client, message) {
      received.push(message);
      if (message.type === 'open') {
        client.documents.set(path.resolve(message.path), {
          initialised: true,
          initialReconciled: false,
          diskBase: canonicalText,
          pendingExternal: null,
          binding: { synced: true, localFileText: () => canonicalText, text: { toString: () => canonicalText } },
        });
      } else if (message.type === 'snapshot') {
        canonicalText = Buffer.from(message.textBase64, 'base64').toString('utf8');
      }
    },
    detachClient() {},
    currentGitCommit() {
      return 'a'.repeat(40);
    },
    async currentGitCommitAsync() {
      return 'a'.repeat(40);
    },
    async ticketRequest(route, options = {}) {
      received.push({ type: 'ticketRequest', route, options });
      if (options.method === 'POST') return { ticket: { id: 'ticket-created' } };
      return { tickets: [] };
    },
    async authRequest(route, options = {}) {
      received.push({ type: 'authRequest', route, options });
      if (route === '/api/spelling/dictionary') return { version: 'test', affBase64: 'YQ==', dicBase64: 'ZA==' };
      if (route === '/api/spelling/words') return { words: ['эквестрия'] };
      if (route === '/api/deleted-branches') return { branches: [{ branch: 'old', files: [] }] };
      if (route.startsWith('/api/deleted-branches/document?')) {
        return {
          branch: 'old',
          relativePath: 'localisation/russian/review_l_russian.yml',
          textBase64: Buffer.from('archived', 'utf8').toString('base64'),
          comments: [],
        };
      }
      throw new Error('Unexpected auth route');
    },
  };
  hub.diffCache = new DiffCache(path.join(state, 'diff-cache'));
  await hub.diffCache.set('test', 'cached-diff', { left: 'a', right: 'b' });
  const review = await startReviewServer(hub, {
    repo: repository,
    state,
    workspace: 'test',
    user: 'Reviewer',
    color: '#abcdef',
  });
  try {
    const discovery = JSON.parse(await fs.readFile(review.discoveryPath, 'utf8'));
    assert.match(discovery.origin, /^http:\/\/127\.0\.0\.1:\d+$/u);
    assert.equal(discovery.token.length >= 40, true);

    const index = await fetch(`${discovery.origin}/`);
    assert.equal(index.status, 200);
    assert.match(index.headers.get('content-security-policy'), /frame-ancestors 'self'/u);
    assert.match(index.headers.get('content-security-policy'), /frame-src 'self'/u);
    assert.match(await index.text(), /E[aA]W Localisation Hub/u);

    const unauthorized = await fetch(`${discovery.origin}/api/bootstrap?path=${encodeURIComponent(tracked)}`);
    assert.equal(unauthorized.status, 401);
    const bootstrap = await fetch(`${discovery.origin}/api/bootstrap?path=${encodeURIComponent(tracked)}`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(bootstrap.status, 200);
    const payload = await bootstrap.json();
    assert.equal(payload.path, tracked);
    assert.equal(Buffer.from(payload.textBase64, 'base64').toString('utf8').includes('REVIEW_KEY'), true);
    const lastReview = JSON.parse(await fs.readFile(path.join(state, 'last-review.json'), 'utf8'));
    assert.equal(lastReview.path, tracked);
    const listed = await fetch(`${discovery.origin}/api/localisation-files`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(listed.status, 200);
    assert.deepEqual(
      (await listed.json()).files.map(({ relativePath }) => relativePath),
      ['localisation/replace/english/review_l_english.yml', 'localisation/russian/review_l_russian.yml'],
    );
    assert.equal((await fetch(`${discovery.origin}/api/deleted-branches`)).status, 401);
    const archivedBranches = await fetch(`${discovery.origin}/api/deleted-branches`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(archivedBranches.status, 200);
    assert.equal((await archivedBranches.json()).branches[0].branch, 'old');
    const archivedDocument = await fetch(
      `${discovery.origin}/api/deleted-branches/document?branch=old&path=localisation%2Frussian%2Freview_l_russian.yml`,
      { headers: { Authorization: `Bearer ${discovery.token}` } },
    );
    assert.equal(archivedDocument.status, 200);
    assert.equal(Buffer.from((await archivedDocument.json()).textBase64, 'base64').toString('utf8'), 'archived');
    const keyIndexUnauthorized = await fetch(`${discovery.origin}/api/localisation-key-index`);
    assert.equal(keyIndexUnauthorized.status, 401);
    const keyIndexResponse = await fetch(`${discovery.origin}/api/localisation-key-index`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(keyIndexResponse.status, 200);
    const keyIndex = await keyIndexResponse.json();
    assert.equal(keyIndex.complete, true);
    assert.deepEqual(keyIndex.languages.russian.keys, ['REVIEW_KEY']);
    const unchangedKeyIndex = await fetch(`${discovery.origin}/api/localisation-key-index`, {
      headers: { Authorization: `Bearer ${discovery.token}`, 'If-None-Match': keyIndexResponse.headers.get('etag') },
    });
    assert.equal(unchangedKeyIndex.status, 304);

    const byteUrl = `${discovery.origin}/api/localisation-file-diagnostics?path=${encodeURIComponent(tracked)}`;
    assert.equal((await fetch(byteUrl)).status, 401);
    const byteResponse = await fetch(byteUrl, { headers: { Authorization: `Bearer ${discovery.token}` } });
    assert.equal(byteResponse.status, 200);
    assert.equal((await byteResponse.json()).diagnostics[0].code, 'disk-missing-utf8-bom');
    const invalidByteResponse = await fetch(
      `${discovery.origin}/api/localisation-file-diagnostics?path=..%2Foutside.yml`,
      { headers: { Authorization: `Bearer ${discovery.token}` } },
    );
    assert.equal(invalidByteResponse.status, 400);

    const gitHeadUrl = `${discovery.origin}/api/git-history/head?path=${encodeURIComponent(tracked)}`;
    assert.equal((await fetch(gitHeadUrl)).status, 401);
    const gitHead = await fetch(gitHeadUrl, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(gitHead.status, 200);
    assert.deepEqual(await gitHead.json(), { headCommit: 'a'.repeat(40) });
    const invalidGitHead = await fetch(
      `${discovery.origin}/api/git-history/head?path=${encodeURIComponent(path.join(temporary, 'outside.yml'))}`,
      { headers: { Authorization: `Bearer ${discovery.token}` } },
    );
    assert.equal(invalidGitHead.status, 400);

    const spellingUnauthorized = await fetch(`${discovery.origin}/api/spelling/dictionary`);
    assert.equal(spellingUnauthorized.status, 401);
    const spelling = await fetch(`${discovery.origin}/api/spelling/dictionary`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(spelling.status, 200);
    assert.equal((await spelling.json()).version, 'test');
    assert.ok(received.some(({ type, route }) => type === 'authRequest' && route === '/api/spelling/dictionary'));
    const spellingAgain = await fetch(`${discovery.origin}/api/spelling/dictionary`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(spellingAgain.status, 200);
    assert.equal(
      received.filter(({ type, route }) => type === 'authRequest' && route === '/api/spelling/dictionary').length,
      1,
      'Agent must cache the immutable base dictionary for all Review windows',
    );
    const remoteCheckForbidden = await fetch(`${discovery.origin}/api/spelling/check`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(remoteCheckForbidden.status, 405, 'document text must never be proxied for spellchecking');

    const languageUnauthorized = await fetch(`${discovery.origin}/api/ui-language`);
    assert.equal(languageUnauthorized.status, 401);
    const languageHeaders = { Authorization: `Bearer ${discovery.token}`, 'Content-Type': 'application/json' };
    const languageSaved = await fetch(`${discovery.origin}/api/ui-language`, {
      method: 'POST',
      headers: languageHeaders,
      body: JSON.stringify({ preference: 'en' }),
    });
    assert.equal(languageSaved.status, 200);
    assert.equal((await languageSaved.json()).language, 'en');
    const languageLoaded = await fetch(`${discovery.origin}/api/ui-language`, { headers: languageHeaders });
    assert.equal((await languageLoaded.json()).preference, 'en');
    for (const body of ['{broken', JSON.stringify({ preference: 'other' }), 'x'.repeat(1025)]) {
      const invalid = await fetch(`${discovery.origin}/api/ui-language`, {
        method: 'POST',
        headers: languageHeaders,
        body,
      });
      assert.equal(invalid.status, 400);
    }
    const languageForeignOrigin = await fetch(`${discovery.origin}/api/ui-language`, {
      method: 'POST',
      headers: { ...languageHeaders, Origin: 'https://attacker.invalid' },
      body: JSON.stringify({ preference: 'ru' }),
    });
    assert.equal(languageForeignOrigin.status, 403);

    const cacheUnauthorized = await fetch(`${discovery.origin}/api/diff-cache`);
    assert.equal(cacheUnauthorized.status, 401);
    const cacheStats = await fetch(`${discovery.origin}/api/diff-cache`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(cacheStats.status, 200);
    assert.equal((await cacheStats.json()).entries, 1);
    const cacheCleared = await fetch(`${discovery.origin}/api/diff-cache`, {
      method: 'DELETE',
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(cacheCleared.status, 200);
    assert.equal((await cacheCleared.json()).cleared.entries, 1);

    const replaceOriginal = await fetch(
      `${discovery.origin}/api/bootstrap?readonly=english&path=${encodeURIComponent(replaceEnglish)}`,
      {
        headers: { Authorization: `Bearer ${discovery.token}` },
      },
    );
    assert.equal(replaceOriginal.status, 200);
    const replacePayload = await replaceOriginal.json();
    assert.equal(replacePayload.relativePath, 'localisation/replace/english/review_l_english.yml');
    assert.equal(Buffer.from(replacePayload.textBase64, 'base64').toString('utf8').includes('Review original'), true);

    const tickets = await fetch(`${discovery.origin}/api/tickets`, {
      headers: { Authorization: `Bearer ${discovery.token}` },
    });
    assert.equal(tickets.status, 200);
    assert.deepEqual((await tickets.json()).tickets, []);
    const createdTicket = await fetch(`${discovery.origin}/api/tickets`, {
      method: 'POST',
      headers: { Authorization: `Bearer ${discovery.token}`, 'Content-Type': 'application/json' },
      body: JSON.stringify({ title: 'Review ticket', files: ['localisation/russian/review_l_russian.yml'] }),
    });
    assert.equal(createdTicket.status, 200);
    assert.equal((await createdTicket.json()).ticket.id, 'ticket-created');
    const forwarded = received.find(
      ({ type, options: requestOptions }) => type === 'ticketRequest' && requestOptions?.method === 'POST',
    );
    const forwardedBody = JSON.parse(forwarded.options.body);
    assert.equal(forwardedBody.baseBranch, 'test');
    assert.equal(forwardedBody.baseCommit, 'a'.repeat(40));

    const escaped = await fetch(
      `${discovery.origin}/api/bootstrap?path=${encodeURIComponent(path.join(temporary, 'outside.yml'))}`,
      {
        headers: { Authorization: `Bearer ${discovery.token}` },
      },
    );
    assert.equal(escaped.status, 400);

    const socketUrl =
      discovery.origin.replace('http:', 'ws:') + `/review-socket?token=${encodeURIComponent(discovery.token)}`;
    const rejected = new WebSocket(socketUrl, { origin: 'https://attacker.invalid' });
    await assert.rejects(waitForOpen(rejected));

    const socket = new WebSocket(socketUrl, { origin: discovery.origin });
    const helloPromise = waitForMessage(socket);
    await waitForOpen(socket);
    assert.equal((await helloPromise).type, 'agentHello');
    socket.send(
      JSON.stringify({
        type: 'open',
        path: tracked,
        textBase64: Buffer.from('l_russian:\n REVIEW_KEY:0 "Review"\n', 'utf8').toString('base64'),
      }),
    );
    await waitUntil(() => received.some(({ type }) => type === 'open'), 'Review open message');
    assert.equal(received.at(-1)?.type, 'open');
    const changed = 'l_russian:\n REVIEW_KEY:0 "Из Review"\n';
    socket.send(
      JSON.stringify({
        type: 'snapshot',
        path: tracked,
        textBase64: Buffer.from(changed, 'utf8').toString('base64'),
      }),
    );
    await waitUntil(() => received.some(({ type }) => type === 'snapshot'), 'projection changed');
    const opened = hub.client.documents.get(path.resolve(tracked));
    await hub.client.materialiseNow(tracked, opened);
    assert.equal(await fs.readFile(tracked, 'utf8'), opened.diskBase);
    opened.initialReconciled = true;
    await waitUntil(async () => {
      try {
        return (await fs.readFile(tracked, 'utf8')) === `\uFEFF${changed}`;
      } catch {
        return false;
      }
    }, 'Review file materialisation');
    assert.equal(await fs.readFile(tracked, 'utf8'), `\uFEFF${changed}`);
    socket.close();
  } finally {
    await review.close();
    await fs.rm(temporary, { recursive: true, force: true });
  }
});
