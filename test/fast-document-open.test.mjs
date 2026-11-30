import assert from 'node:assert/strict';
import { EventEmitter, once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { WebSocket } from 'ws';
import * as Y from 'yjs';
import { AgentHub } from '../apps/agent/src/agent-hub.mjs';
import { DocumentBinding } from '../apps/agent/src/document-binding.mjs';
import { applyGitStatus, applySyncedMessage } from '../apps/agent/src/git-document-state.mjs';
import { resetPersonalRequest } from '../apps/agent/src/personal-document.mjs';
import { DocumentRoom } from '../apps/server/src/document-room.mjs';
import { attachDocumentSocket } from '../apps/server/src/document-socket.mts';
import {
  createInboundBudget,
  sendDocumentSnapshot,
  sendWithBackpressure,
} from '../apps/server/src/protocol-limits.mts';
import { GitBranchCache } from '../apps/server/src/git-branch-cache.mjs';
import { RoomRegistry } from '../apps/server/src/room-registry.mjs';
import { attachServerWebSockets } from '../apps/server/src/server-websocket.mjs';
import { validateServerMessage } from '../packages/shared/src/protocol-schema.mts';
import { createAppState, resetWorkspaceCollaboration } from '../apps/review/src/app-state.ts';
import { applyCollaborationMessage } from '../apps/review/src/collaboration-messages.ts';
import { acceptDocumentReady, applyDocumentStatus } from '../apps/review/src/document-status.ts';
import { createReservationList } from '../apps/review/src/reservation-list.ts';
import { setUiLanguage } from '../packages/shared/src/ui-language.mts';

const relativePath = 'localisation/russian/example_l_russian.yml';
const documentId = 'general-dev:' + relativePath;
const shared = 'l_russian:\n KEY:0 "Shared"\n';
const actor = { id: 'translator', displayName: 'Translator', roles: ['translator'], color: '#000000' };
const authStore = {
  required: true,
  authenticate: async () => actor,
  requireActiveSession: () => null,
  requirePermanentPassword() {},
  findDirectoryUser: () => actor,
  directory: () => [actor],
};

class TestBinding extends DocumentBinding {
  connect() {}
  startFileWatcher() {}
}

function fixtureBinding(t, local = shared, diskBase = local) {
  const sent = [];
  const emitted = [];
  const hub = {
    options: { user: actor.displayName, workspace: 'general-dev' },
    identity: actor,
    directory: [actor],
    loadPersonalSelection: () => null,
    loadPersonalMode: () => 'mine',
    savePersonalMode: async () => {},
    loadBaseSnapshot: () => ({ text: diskBase }),
    saveBaseSnapshot: async () => {},
    readGitHeadText: () => diskBase,
    updateIdentity() {},
    updateDirectory() {},
    isLocalPresenceId: () => false,
  };
  const binding = new TestBinding(hub, documentId, relativePath);
  t.after(() => {
    resetPersonalRequest(binding);
    binding.document.destroy();
  });
  binding.document.transact(() => binding.text.insert(0, shared), Symbol('fixture'));
  binding.localUpdatePending = false;
  binding.socket = {
    readyState: WebSocket.OPEN,
    send(value) {
      sent.push(typeof value === 'string' ? JSON.parse(value) : value);
    },
  };
  const client = {
    kind: 'review',
    clientId: 'review-test',
    reviewCrdt: true,
    documents: new Map(),
    send: (message) => emitted.push(message),
  };
  binding.attach(client, relativePath, local);
  return { binding, client, sent, emitted, state: client.documents.get(relativePath) };
}

function syncBinding(binding, git = null, historyHeadId = 'h') {
  const position = (i) =>
    Buffer.from(Y.encodeRelativePosition(Y.createRelativePositionFromTypeIndex(binding.text, i))).toString('base64');
  const anchors = { startRelative: position(0), endRelative: position(10) };
  applySyncedMessage(binding, {
    git,
    reservations: [{ id: 'r', assignee: actor.displayName, assigneeId: actor.id, ...anchors }],
    commentThreads: [{ id: 'c', author: actor.displayName, ...anchors }],
    suggestions: [
      { id: 's', author: actor.displayName, status: 'open', originalText: shared.slice(0, 10), ...anchors },
    ],
    presences: [
      { clientId: 'remote', user: 'Other', color: '#123456', caretRelative: position(0), anchorRelative: position(1) },
    ],
    history: [{ id: historyHeadId }],
    historyHeadId,
    reservationUpdates: true,
    discussionUpdates: true,
  });
}

test('Review receives all collaboration data before the personal projection and remains read-only', (t) => {
  const { binding, client, emitted, sent, state } = fixtureBinding(t);
  syncBinding(binding);
  for (const type of [
    'documentSync',
    'reservationSnapshot',
    'commentThread',
    'suggestion',
    'history',
    'presenceSnapshot',
    'reservationTargetSnapshot',
  ]) {
    assert.ok(
      emitted.some((message) => message.type === type),
      'missing early ' + type,
    );
  }
  assert.equal(emitted.find((message) => message.type === 'reservationSnapshot').canUpdate, false);
  assert.equal(state.initialReconciled, false);
  assert.equal(binding.reviewUpdate(client, relativePath, { documentId, updateBase64: '' }), false);
  assert.equal(
    emitted.some((message) => message.type === 'documentReady'),
    false,
  );
  const request = sent.find((message) => message.type === 'personal-projection-get');
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: request.requestId,
    revision: 'legacy',
    textBase64: Buffer.from(shared).toString('base64'),
  });
  assert.equal(state.initialReconciled, true);
  assert.equal(
    emitted.some((message) => message.type === 'documentReady'),
    true,
  );
});

test('initial reconciliation uses the original disk text after the early view replaces mirror', (t) => {
  const local = shared.replace('Shared', 'External disk change');
  const { binding, emitted, state, sent } = fixtureBinding(t, local, shared);
  let check;
  binding.requestDiskMergeCheck = (...arguments_) => {
    check = arguments_;
    return new Promise(() => {});
  };
  syncBinding(binding);
  assert.equal(state.mirror, shared);
  assert.equal(state.initialDiskText, local);
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: sent.find((message) => message.type === 'personal-projection-get').requestId,
    revision: 'legacy',
    textBase64: Buffer.from(shared).toString('base64'),
  });
  assert.equal(check[1], local);
  assert.equal(state.initialReconciled, false);
  assert.equal(
    emitted.some((message) => message.type === 'documentReady'),
    false,
  );
});

function projectionFixture(t, { git, projection }) {
  const { binding, sent } = fixtureBinding(t, shared, git);
  const room = new DocumentRoom('.', documentId, 'in-memory', authStore, { persistedBytesFor: () => 0 }, null, true);
  room.gitBase = { text: git };
  room.document.transact(() => room.document.getText('content').insert(0, shared), 'disk');
  room.history.personalProjection = () => projection;
  t.after(() => room.destroy());
  syncBinding(binding);
  const request = sent.find((message) => message.type === 'personal-projection-get');
  const roundTrip = (payload) => {
    let response;
    room.applyJson(
      {
        identity: actor,
        readyState: WebSocket.OPEN,
        bufferedAmount: 0,
        send: (value) => {
          response = validateServerMessage(JSON.parse(value));
        },
      },
      payload,
    );
    assert.ok(response);
    return response;
  };
  return { binding, sent, request, roundTrip };
}

test('initial projection reuses both known bases and sends an ordinary response to old Agents', (t) => {
  const git = shared.replace('Shared', 'Git');
  for (const [base, projection] of [
    ['shared', shared],
    ['git', git],
  ]) {
    const { binding, request, roundTrip } = projectionFixture(t, { git, projection });
    const response = roundTrip(request);
    assert.equal(response.sameAs, base);
    assert.equal(response.textBase64, undefined);
    binding.receiveServerMessage(response);
    assert.equal(binding.serverPersonalText, projection);
    assert.equal(binding.personalText, projection);
    assert.equal(
      roundTrip({ type: request.type, requestId: request.requestId }).textBase64,
      Buffer.from(projection).toString('base64'),
    );
  }
});

test('initial projection can send a small patch and retries with a full payload if the revision is wrong', (t) => {
  const git = shared.repeat(30);
  const projection = git.replace('Shared', 'Edited');
  const { binding, request, roundTrip, sent } = projectionFixture(t, { git, projection });
  const response = roundTrip(request);
  assert.equal(response.baseSource, 'git');
  assert.equal(response.textBase64, undefined);
  binding.receiveServerMessage({ ...response, revision: '0'.repeat(64) });
  const retry = sent.at(-1);
  assert.notEqual(retry.requestId, request.requestId);
  assert.equal(retry.gitBaseRevision, undefined);
  assert.equal(retry.sharedRevision, undefined);
  binding.receiveServerMessage(roundTrip(retry));
  assert.equal(binding.serverPersonalText, projection);
});

function openPeer(server, fastOpen) {
  const endpoint = new URL('ws://127.0.0.1:' + server.address().port);
  endpoint.searchParams.set('document', documentId);
  if (fastOpen) {
    endpoint.searchParams.set('fastOpen', '1');
    endpoint.searchParams.set('head', 'a'.repeat(40));
    endpoint.searchParams.set('blob', 'b'.repeat(40));
  }
  const peer = new WebSocket(endpoint, { perMessageDeflate: fastOpen });
  const messages = [];
  peer.on('message', (data, binary) => messages.push(binary ? { binary: data } : JSON.parse(data.toString())));
  return { peer, messages };
}

async function waitForMessage({ peer, messages }, predicate) {
  const signal = AbortSignal.timeout(4000);
  while (!messages.find(predicate)) await once(peer, 'message', { signal });
  return messages.find(predicate);
}

test('a saved room opens read-only before Git completes while a legacy peer waits', { timeout: 10000 }, async (t) => {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-fast-room-'));
  const snapshot = { branch: 'general-dev', commit: 'a'.repeat(40), blob: 'b'.repeat(40), checkedAt: 1, text: shared };
  const pending = Promise.withResolvers();
  const entered = Promise.withResolvers();
  const legacyEntered = Promise.withResolvers();
  let hasSaved = false;
  let calls = 0;
  const canonicalSource = {
    enabled: true,
    refreshMilliseconds: 60000,
    hasFreshBranch: () => false,
    changedFilesSince: async () => [],
    async snapshot() {
      if (!hasSaved) return snapshot;
      if (++calls === 1) entered.resolve();
      else legacyEntered.resolve();
      return pending.promise;
    },
  };
  const registry = new RoomRegistry(
    directory,
    authStore,
    (dir, id, store, registry, base, skipCanonical) =>
      DocumentRoom.load(dir, id, store, registry, canonicalSource, base, false, skipCanonical),
    fs.writeFile,
    canonicalSource,
  );
  await fs.mkdir(path.join(directory, 'documents'));
  await registry.initialise();
  const room = await registry.get(documentId);
  const content = room.document.getText('content');
  const encodeAnchor = (offset) =>
    Buffer.from(Y.encodeRelativePosition(Y.createRelativePositionFromTypeIndex(content, offset))).toString('base64');
  const startRelative = encodeAnchor(12);
  const endRelative = encodeAnchor(content.length);
  room.applyJson(
    { identity: actor, readyState: WebSocket.OPEN },
    {
      type: 'reservation-create',
      id: 'existing',
      startRelative,
      endRelative,
      initialKeys: ['KEY'],
    },
  );
  await room.persist();
  registry.rooms.delete(documentId);
  room.destroy();
  hasSaved = true;

  const server = http.createServer();
  const { websocketServer } = attachServerWebSockets({
    httpServer: server,
    authStore,
    roomRegistry: registry,
    canonicalSource,
    getRoom: (id, base, options) => registry.get(id, base, options),
    ticketStore: { assertDocumentAccess() {}, async noteParticipant() {}, documentWritable: () => true },
    isShuttingDown: () => false,
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(async () => {
    pending.resolve(snapshot);
    for (const client of websocketServer.clients) client.terminate();
    await new Promise((resolve) => server.close(resolve));
    await registry.close();
    assert.equal(path.dirname(directory), os.tmpdir());
    await fs.rm(directory, { recursive: true, force: true });
  });

  const modern = openPeer(server, true);
  await entered.promise;
  const synced = await waitForMessage(modern, (message) => message.type === 'synced');
  validateServerMessage(synced);
  assert.equal(synced.git.status, 'checking');
  assert.equal(synced.reservations[0].id, 'existing');
  assert.ok(modern.messages[0].binary);
  assert.ok(modern.peer.extensions.includes('permessage-deflate'));
  const requestId = 'attempt-before-git';
  modern.peer.send(JSON.stringify({ type: 'comment-create', id: 'blocked', requestId }));
  const denied = await waitForMessage(modern, (message) => message.requestId === requestId);
  assert.equal(denied.status, 'error');
  assert.match(denied.message, /checking/u);

  const old = openPeer(server, false);
  await legacyEntered.promise;
  assert.equal(old.peer.extensions, '');
  assert.deepEqual(old.messages, []);
  pending.resolve(snapshot);
  const final = await waitForMessage(modern, (message) => message.type === 'git-status');
  assert.equal(final.status, 'current');
  modern.peer.send(
    JSON.stringify({
      type: 'comment-create',
      id: 'allowed',
      requestId: 'after-git',
      messageId: 'message',
      startRelative,
      endRelative,
      body: 'Available after Git',
    }),
  );
  assert.equal((await waitForMessage(modern, (message) => message.requestId === 'after-git')).status, 'saved');
  assert.equal((await waitForMessage(old, (message) => message.type === 'synced')).git.status, 'file-outdated');
});

test('returning to the existing Git base clears a conflict with the abandoned commit', async (t) => {
  const room = new DocumentRoom('.', documentId, 'in-memory', authStore, { persistedBytesFor: () => 0 }, null, true);
  t.after(() => room.destroy());
  const original = { branch: 'general-dev', commit: 'a'.repeat(40), blob: 'b'.repeat(40), checkedAt: 1, text: shared };
  room.gitBase = original;
  const edited = shared.replace('Shared', 'Edited in Review');
  room.document.transact(() => room.document.getText('content').insert(0, edited), 'disk');
  await room.applyCanonicalSnapshot({
    ...original,
    commit: 'c'.repeat(40),
    blob: 'd'.repeat(40),
    checkedAt: 2,
    text: shared.replace('Shared', 'Edited in Git'),
  });
  assert.equal(room.gitConflict, true);
  await room.applyCanonicalSnapshot({ ...original, checkedAt: 3 });
  assert.equal(room.gitConflict, false);
  assert.equal(room.pendingGitSnapshot, null);
  assert.equal(room.currentText(), edited);
});

test('resolving a confirmed conflict leaves a newer fast-open check read-only', async (t) => {
  const room = new DocumentRoom('.', documentId, 'in-memory', authStore, { persistedBytesFor: () => 0 }, null, true);
  t.after(() => room.destroy());
  const original = { branch: 'general-dev', commit: 'a'.repeat(40), blob: 'b'.repeat(40), checkedAt: 1, text: shared };
  room.gitBase = original;
  room.document.transact(() => room.document.getText('content').insert(0, shared.replace('Shared', 'Review')), 'disk');
  const newer = { ...original, commit: 'c'.repeat(40), blob: 'd'.repeat(40), text: shared.replace('Shared', 'Git') };
  await room.applyCanonicalSnapshot(newer);
  const statuses = [];
  const peer = {
    gitChecking: true,
    gitWritable: false,
    localHead: newer.commit,
    localBlob: newer.blob,
    bufferedAmount: 0,
    readyState: WebSocket.OPEN,
    send: (value) => statuses.push(JSON.parse(value)),
  };
  room.clients.add(peer);
  const [conflict] = room.serialiseGitConflicts();
  room.applyJson(
    { identity: actor, readyState: WebSocket.OPEN },
    { type: 'git-conflict-resolve', key: conflict.key, conflictId: conflict.conflictId, choice: 'collaborative' },
  );
  assert.equal(room.gitConflict, false);
  assert.equal(room.clientWritable(peer), false);
  assert.equal(
    statuses.some(({ type }) => type === 'git-status'),
    false,
  );

  await room.applyCanonicalSnapshot(newer);
  assert.equal(room.clientWritable(peer), true);
  assert.equal(statuses.findLast(({ type }) => type === 'git-status').status, 'current');
});

test('the server skips reset and sparse checkout when the fetched branch has not changed', async (t) => {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-fast-git-'));
  t.after(async () => {
    assert.equal(path.dirname(directory), os.tmpdir());
    await fs.rm(directory, { recursive: true, force: true });
  });
  const cache = new GitBranchCache(directory, 'https://example.invalid/repo');
  await fs.mkdir(path.join(cache.branchDirectory('general-dev'), '.git'), { recursive: true });
  const commands = [];
  cache.git = async (_cwd, args) => {
    commands.push(args[0]);
    if (args[0] === 'remote') return cache.sourceUrl('general-dev');
    if (args[0] === 'rev-parse') return 'a'.repeat(40);
  };
  const result = await cache.refreshBranch('general-dev', { force: true });
  assert.ok(result.checkedAt);
  assert.ok(commands.includes('fetch'));
  assert.equal(commands.includes('reset'), false);
  assert.equal(commands.includes('sparse-checkout'), false);
});

test('a Git fetch timeout releases the branch operation and reports stale state until the next check', async (t) => {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-git-timeout-'));
  t.after(async () => {
    assert.equal(path.dirname(directory), os.tmpdir());
    await fs.rm(directory, { recursive: true, force: true });
  });
  // Disable the freshness window so the second call actually retries the fetch.
  const cache = new GitBranchCache(directory, 'https://example.invalid/repo', { refreshMilliseconds: 0 });
  await fs.mkdir(path.join(cache.branchDirectory('general-dev'), '.git'), { recursive: true });
  let failFetch = true;
  cache.git = async (_cwd, args, { timeout } = {}) => {
    if (args[0] === 'remote') return cache.sourceUrl('general-dev');
    if (args[0] === 'rev-parse') return 'a'.repeat(40);
    if (args[0] === 'fetch' || args[0] === 'ls-remote') assert.ok(timeout > 0);
    if (failFetch && (args[0] === 'fetch' || args[0] === 'ls-remote')) throw new Error('Git timed out');
  };
  const stale = await cache.refreshBranch('general-dev', { force: true });
  assert.equal(stale.stale, true);
  assert.equal(stale.deleted, false);
  assert.equal(cache.operations.size, 0);
  failFetch = false;
  const current = await cache.refreshBranch('general-dev', { force: true });
  assert.equal(current.stale, undefined);
});

test('Review renders a loading state until the first empty reservation snapshot', (t) => {
  const previousDocument = globalThis.document;
  const list = {
    children: [],
    insertBefore(node) {
      this.children.push(node);
    },
  };
  const count = {};
  globalThis.document = {
    createElement: () => ({ setAttribute() {} }),
    querySelector: (selector) => (selector === '#reservation-list' ? list : count),
  };
  t.after(() => {
    globalThis.document = previousDocument;
  });
  setUiLanguage('en');
  const state = createAppState();
  const render = createReservationList({
    state,
    deleteReservation: {},
    onSelect() {},
    jumpToBytes() {},
    showToast() {},
  });
  render();
  assert.equal(list.children[0].textContent, 'Loading reservations…');
  assert.equal(count.textContent, '');
  applyCollaborationMessage(state, { type: 'reservationSnapshot', reservations: [] }, () => {});
  render();
  assert.equal(list.children[0].textContent, 'No reservations.');
  assert.equal(count.textContent, '0');
});

test('a mutation received during Git checking is rejected even when processed after confirmation', async () => {
  const enteringRead = Promise.withResolvers();
  const finishRead = Promise.withResolvers();
  const received = [];
  const results = [];
  const socket = Object.assign(new EventEmitter(), {
    readyState: WebSocket.OPEN,
    bufferedAmount: 0,
    gitChecking: true,
    inboundBudget: createInboundBudget(),
    send: (payload) => results.push(JSON.parse(payload)),
  });
  attachDocumentSocket({
    socket,
    documentId,
    room: {
      clientWritable: () => !socket.gitChecking,
      async receiveJson(_socket, message) {
        received.push(message.type);
        if (message.type === 'history-get') {
          enteringRead.resolve();
          await finishRead.promise;
        }
      },
    },
    ticketStore: { documentWritable: () => true },
    authoriseSession() {},
    isShuttingDown: () => false,
  });
  socket.emit('message', Buffer.from(JSON.stringify({ type: 'history-get', id: 'read' })), false);
  await enteringRead.promise;
  socket.emit(
    'message',
    Buffer.from(JSON.stringify({ type: 'comment-create', id: 'blocked', requestId: 'queued' })),
    false,
  );
  socket.gitChecking = false;
  finishRead.resolve();
  await socket.messageQueue;
  assert.deepEqual(received, ['history-get']);
  assert.equal(results[0].status, 'error');
});

test(
  'a fast-open client joining a completing canonical refresh still receives git-status',
  { timeout: 10000 },
  async (t) => {
    const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-fast-race-'));
    const snapshot = {
      branch: 'general-dev',
      commit: 'a'.repeat(40),
      blob: 'b'.repeat(40),
      checkedAt: 1,
      text: shared,
    };
    const canonicalSource = {
      enabled: true,
      refreshMilliseconds: 60000,
      hasFreshBranch: () => false,
      changedFilesSince: async () => [],
      snapshot: async () => snapshot,
    };
    const registry = new RoomRegistry(
      directory,
      authStore,
      (dir, id, store, roomRegistry, base, skipCanonical) =>
        DocumentRoom.load(dir, id, store, roomRegistry, canonicalSource, base, false, skipCanonical),
      fs.writeFile,
      canonicalSource,
    );
    await fs.mkdir(path.join(directory, 'documents'));
    await registry.initialise();
    const room = await registry.get(documentId);
    await room.persist();
    const inFlight = Promise.withResolvers();
    room.canonicalRefresh = inFlight.promise.finally(() => {
      room.canonicalRefresh = null;
    });

    const server = http.createServer();
    const { websocketServer } = attachServerWebSockets({
      httpServer: server,
      authStore,
      roomRegistry: registry,
      canonicalSource,
      getRoom: (id, base, options) => registry.get(id, base, options),
      ticketStore: { assertDocumentAccess() {}, async noteParticipant() {}, documentWritable: () => true },
      isShuttingDown: () => false,
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    t.after(async () => {
      inFlight.resolve(snapshot);
      for (const client of websocketServer.clients) client.terminate();
      await new Promise((resolve) => server.close(resolve));
      await registry.close();
      assert.equal(path.dirname(directory), os.tmpdir());
      await fs.rm(directory, { recursive: true, force: true });
    });

    const peer = openPeer(server, true);
    const synced = await waitForMessage(peer, (message) => message.type === 'synced');
    assert.equal(synced.git.status, 'checking');
    inFlight.resolve(snapshot);
    const status = await waitForMessage(peer, (message) => message.type === 'git-status');
    assert.equal(status.status, 'current');
  },
);

test('reverting the file on disk clears an initial disk conflict and marks the document ready', async (t) => {
  const local = shared.replace('Shared', 'External disk change');
  const { binding, client, emitted, state, sent } = fixtureBinding(t, local, shared);
  binding.requestDiskMergeCheck = () => new Promise(() => {});
  syncBinding(binding);
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: sent.find((message) => message.type === 'personal-projection-get').requestId,
    revision: 'legacy',
    textBase64: Buffer.from(shared).toString('base64'),
  });
  assert.equal(state.initialReconciled, false);
  assert.ok(state.pendingExternal);

  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-fast-disk-'));
  const filePath = path.join(directory, 'example_l_russian.yml');
  await fs.writeFile(filePath, shared, 'utf8');
  t.after(async () => {
    assert.equal(path.dirname(directory), os.tmpdir());
    await fs.rm(directory, { recursive: true, force: true });
  });
  client.documents.delete(relativePath);
  client.documents.set(filePath, state);
  binding.readDiskText = async () => shared;
  await binding.checkDiskChange(client, filePath, state);
  assert.equal(state.pendingExternal, null);
  assert.equal(state.initialReconciled, true);
  assert.equal(
    emitted.some((message) => message.type === 'externalConflictReset'),
    true,
  );
  assert.equal(
    emitted.some((message) => message.type === 'documentReady'),
    true,
  );
});

test('reconnecting via fastOpen restores reservationUpdates after git-status becomes current', (t) => {
  const { binding, emitted, sent, state } = fixtureBinding(t);
  syncBinding(binding);
  const firstRequest = sent.find((message) => message.type === 'personal-projection-get');
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: firstRequest.requestId,
    revision: 'rev-1',
    textBase64: Buffer.from(shared).toString('base64'),
  });
  assert.equal(state.initialised, true);

  emitted.length = 0;
  sent.length = 0;
  resetPersonalRequest(binding);
  binding.pendingUpdateSent = false;
  binding.localUpdatePending = true;
  syncBinding(binding, { status: 'checking', branch: 'general-dev' }, 'after-offline');
  assert.equal(emitted.findLast((message) => message.type === 'history').headId, 'after-offline');
  assert.equal(
    sent.some((message) => message instanceof Uint8Array),
    false,
  );
  binding.refreshAllViews();
  const checkingSnapshot = emitted.findLast((message) => message.type === 'reservationSnapshot');
  assert.equal(checkingSnapshot.canUpdate, false);
  applyGitStatus(binding, { status: 'git-unavailable', branch: 'general-dev' });
  assert.equal(
    sent.some((message) => message instanceof Uint8Array),
    false,
  );

  emitted.length = 0;
  applyGitStatus(binding, { status: 'current', branch: 'general-dev' });
  applyGitStatus(binding, { status: 'branch-outdated', branch: 'general-dev' });
  assert.equal(sent.filter((message) => message instanceof Uint8Array).length, 1);
  const secondRequest = sent.findLast((message) => message.type === 'personal-projection-get');
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: secondRequest.requestId,
    revision: 'rev-2',
    textBase64: Buffer.from(shared).toString('base64'),
  });
  const finalSnapshot = emitted.findLast((message) => message.type === 'reservationSnapshot');
  assert.equal(finalSnapshot.canUpdate, true);
  assert.equal(
    emitted.some((message) => message.type === 'documentReady'),
    true,
  );
});

test('a personal Git conflict can be resolved before initial disk reconciliation', (t) => {
  const { binding, client, emitted, sent, state } = fixtureBinding(t);
  const absolutePath = path.resolve(relativePath);
  client.documents.delete(relativePath);
  client.documents.set(absolutePath, state);
  syncBinding(binding);
  const request = sent.findLast(({ type }) => type === 'personal-projection-get');
  const conflict = { key: 'KEY', id: 'conflict' };
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: request.requestId,
    textBase64: Buffer.from(shared).toString('base64'),
    gitConflicts: [conflict],
  });
  assert.equal(state.initialReconciled, false);
  assert.equal(state.readySent, false);

  const choose = (conflictId) =>
    AgentHub.prototype.receiveClientMessage.call(binding.hub, client, {
      type: 'personalConflictResolve',
      path: absolutePath,
      key: conflict.key,
      conflictId,
      choice: 'git',
    });
  choose('outdated-conflict');
  assert.equal(
    sent.some(({ type }) => type === 'personal-projection-resolve'),
    false,
  );
  choose(conflict.id);
  assert.equal(sent.findLast(({ type }) => type === 'personal-projection-resolve').conflictId, conflict.id);
  assert.equal(state.initialReconciled, false);

  const retry = sent.findLast(({ type }) => type === 'personal-projection-get');
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: retry.requestId,
    textBase64: Buffer.from(shared).toString('base64'),
    gitConflicts: [],
  });
  assert.equal(state.initialReconciled, true);
  assert.ok(emitted.some(({ type }) => type === 'documentReady'));
});

test('switching to Git clears a stale personal selection and completes disk reconciliation', (t) => {
  const { binding, client, sent, state } = fixtureBinding(t);
  const absolutePath = path.resolve(relativePath);
  client.documents.delete(relativePath);
  client.documents.set(absolutePath, state);
  binding.personalSelectionSnapshot = { text: 'previous selection', gitHash: 'stale' };
  syncBinding(binding);
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: sent.findLast(({ type }) => type === 'personal-projection-get').requestId,
    textBase64: Buffer.from(shared).toString('base64'),
  });
  assert.equal(binding.personalSelectionStale, true);
  assert.equal(state.initialReconciled, false);

  AgentHub.prototype.receiveClientMessage.call(binding.hub, client, {
    type: 'personalFileMaterialize',
    path: absolutePath,
    mode: 'git',
  });
  assert.equal(binding.personalSelectionStale, false);
  assert.equal(binding.personalMaterialisationMode, 'git');
  assert.equal(state.initialReconciled, true);
  assert.equal(state.readySent, true);
});

test('two individually valid large startup frames are sent in order with subsequent room updates', () => {
  const sent = [];
  const socket = Object.assign(new EventEmitter(), {
    readyState: WebSocket.OPEN,
    bufferedAmount: 0,
    send(value, options, done) {
      this.bufferedAmount = Buffer.byteLength(value);
      sent.push({
        value,
        options,
        complete: () => {
          this.bufferedAmount = 0;
          done?.();
        },
      });
    },
    close() {
      assert.fail('Two valid startup frames caused an unnecessary disconnect');
    },
  });
  const update = Buffer.alloc(12 * 1024 * 1024);
  const snapshot = ' '.repeat(5 * 1024 * 1024);
  assert.equal(sendDocumentSnapshot(socket, update, snapshot), true);
  assert.equal(sendWithBackpressure(socket, 'next update'), true);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].value, update);
  sent[0].complete();
  assert.equal(sent.length, 2);
  assert.equal(sent[1].value, snapshot);
  sent[1].complete();
  assert.equal(sent[2].value, 'next update');
  sent[2].complete();
});

test('late client attachment seeds an empty canSeed room instead of wiping mirror', (t) => {
  const sent = [];
  const emitted = [];
  const hub = {
    options: { user: actor.displayName, workspace: 'general-dev' },
    identity: actor,
    directory: [actor],
    loadPersonalSelection: () => null,
    loadPersonalMode: () => 'mine',
    loadBaseSnapshot: () => ({ text: shared }),
    saveBaseSnapshot: async () => {},
    readGitHeadText: () => shared,
    updateIdentity() {},
    updateDirectory() {},
    isLocalPresenceId: () => false,
  };
  const binding = new TestBinding(hub, documentId, relativePath);
  t.after(() => {
    resetPersonalRequest(binding);
    binding.document.destroy();
  });
  binding.socket = {
    readyState: WebSocket.OPEN,
    send: (value) => sent.push(typeof value === 'string' ? JSON.parse(value) : value),
  };
  applySyncedMessage(binding, { canSeed: true, reservations: [], commentThreads: [], suggestions: [] });
  assert.equal(binding.text.toString(), '');

  const client = {
    kind: 'review',
    clientId: 'late-review',
    reviewCrdt: true,
    documents: new Map(),
    send: (message) => emitted.push(message),
  };
  binding.attach(client, relativePath, shared);
  assert.equal(binding.text.toString(), shared);
  assert.equal(client.documents.get(relativePath).mirror, shared);
  assert.equal(
    sent.some((message) => message.type === 'personal-projection-get'),
    true,
  );
});

test('GitBranchCache.snapshot bounds retries when superseded concurrently', async (t) => {
  const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-fast-supersede-'));
  const filePath = path.join(directory, ...relativePath.split('/'));
  await fs.mkdir(path.dirname(filePath), { recursive: true });
  await fs.writeFile(filePath, shared, 'utf8');
  t.after(async () => {
    assert.equal(path.dirname(directory), os.tmpdir());
    await fs.rm(directory, { recursive: true, force: true });
  });
  const cache = new GitBranchCache(directory, 'https://example.invalid/repo');
  let attempts = 0;
  cache.refreshBranch = async () => {
    attempts += 1;
    const entry = { branch: 'general-dev', commit: 'a'.repeat(40), checkedAt: attempts, directory };
    cache.branches.set('general-dev', { ...entry, superseded: true });
    return entry;
  };
  cache.git = async () => 'b'.repeat(40);
  await assert.rejects(() => cache.snapshot(documentId), /superseded by concurrent updates/u);
  assert.equal(attempts, 4);
});

test('Review keeps delete disabled while read-only and shows reconciling for unready git-branch-outdated', (t) => {
  const previousDocument = globalThis.document;
  const makeNode = () => {
    const listeners = new Map();
    const node = {
      children: [],
      attributes: new Map(),
      className: '',
      textContent: '',
      hidden: false,
      open: false,
      style: { setProperty() {} },
      setAttribute(name, value) {
        this.attributes.set(name, value);
      },
      addEventListener(name, handler) {
        listeners.set(name, handler);
      },
      click() {
        listeners.get('click')?.();
      },
      append(...items) {
        this.children.push(...items);
      },
      replaceChildren(...items) {
        this.children = [...items];
      },
      closest() {
        return null;
      },
      insertBefore(item, before) {
        const index = before ? this.children.indexOf(before) : -1;
        if (index >= 0) this.children.splice(index, 0, item);
        else this.children.push(item);
      },
      get lastElementChild() {
        return this.children.at(-1);
      },
    };
    return node;
  };
  const list = makeNode();
  const count = makeNode();
  const branchNotice = makeNode();
  const filesNotice = makeNode();
  const fileBlock = makeNode();
  globalThis.document = {
    createElement: () => makeNode(),
    querySelector: (selector) =>
      ({
        '#reservation-list': list,
        '#reservation-count': count,
        '#git-branch-notice': branchNotice,
        '#git-files-notice': filesNotice,
        '#git-file-block': fileBlock,
      })[selector] ?? null,
  };
  t.after(() => {
    globalThis.document = previousDocument;
  });
  setUiLanguage('en');

  const state = createAppState();
  const deleteReservation = { disabled: true };
  let editable = false;
  const render = createReservationList({
    state,
    deleteReservation,
    canEditReservations: () => editable,
    onSelect() {},
    jumpToBytes() {},
    showToast() {},
  });
  applyCollaborationMessage(
    state,
    {
      type: 'reservationSnapshot',
      reservations: [
        {
          id: 'r1',
          assignee: 'Alice',
          assigneeId: 'a1',
          color: '#112233',
          keyCount: 1,
          status: 'active',
          startByte: 0,
          endByte: 5,
        },
      ],
    },
    () => {},
  );
  render();
  const entryButton = list.children[0].children[1].children[0];
  entryButton.click();
  assert.equal(deleteReservation.disabled, true);
  editable = true;
  entryButton.click();
  assert.equal(deleteReservation.disabled, false);

  let statusText = '';
  applyDocumentStatus(
    { status: 'git-branch-outdated', branch: 'general-dev', changedFiles: [] },
    { workspace: 'general-dev', ready: false },
    { updateOptions() {} },
    (text) => {
      statusText = text;
    },
  );
  assert.equal(statusText, 'Reconciling the local file…');

  const status = (value, branch = state.workspace) =>
    applyDocumentStatus({ status: value, branch }, state, { updateOptions() {} }, () => {});
  state.workspace = 'general-dev';
  state.relativePath = relativePath;
  assert.equal(acceptDocumentReady({ documentId, workspace: 'general-dev' }, state), true);
  status('syncing');
  assert.equal(state.ready, false);
  status('online');
  assert.equal(state.ready, true, 'an older Agent sends no second documentReady');
  // Switching branches must ignore a late documentReady from the previous branch.
  state.workspace = 'feature-branch';
  state.ready = false;
  resetWorkspaceCollaboration(state);
  assert.equal(acceptDocumentReady({ documentId, workspace: 'general-dev' }, state), false);
  assert.equal(state.ready, false);
  assert.equal(state.readyDocumentId, '');
  status('online', 'feature-branch');
  assert.equal(state.ready, false, 'a late documentReady from another branch must not unlock the new branch');

  state.workspace = 'general-dev';
  state.documentReadyOnReconnect = true;
  assert.equal(acceptDocumentReady({ documentId, workspace: 'general-dev' }, state), true);
  status('git-checking');
  status('online');
  assert.equal(state.ready, false, 'a current Agent must confirm readiness explicitly');
});

test(
  'missing canonical files and long internal errors close sockets with a bounded reason',
  { timeout: 10000 },
  async (t) => {
    const directory = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-fast-close-'));
    const cache = new GitBranchCache(directory, 'https://example.invalid/repo');
    const branchEntry = { branch: 'general-dev', commit: 'a'.repeat(40), checkedAt: 1, directory };
    cache.branches.set('general-dev', branchEntry);
    cache.refreshBranch = async () => branchEntry;
    cache.git = async () => {
      throw Object.assign(new Error('Command failed: git rev-parse ' + 'x'.repeat(250)), { code: 128 });
    };
    await assert.rejects(
      () => cache.snapshot(documentId),
      (error) => error.closeCode === 1011 && Buffer.byteLength(error.message, 'utf8') <= 123,
    );

    const server = http.createServer();
    const { websocketServer } = attachServerWebSockets({
      httpServer: server,
      authStore,
      roomRegistry: { isUnavailableBranch: () => false, rooms: new Map(), hasSavedState: () => false },
      canonicalSource: {
        enabled: true,
        hasFreshBranch: () => false,
        snapshot: async () => {
          throw new Error('Unexpected verbose Git failure: ' + 'z'.repeat(300));
        },
      },
      getRoom: async () => {
        throw new Error('unreachable');
      },
      ticketStore: { assertDocumentAccess() {}, async noteParticipant() {}, documentWritable: () => true },
      isShuttingDown: () => false,
    });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    t.after(async () => {
      for (const client of websocketServer.clients) client.terminate();
      await new Promise((resolve) => server.close(resolve));
      assert.equal(path.dirname(directory), os.tmpdir());
      await fs.rm(directory, { recursive: true, force: true });
    });

    const { peer } = openPeer(server, false);
    const [code, reasonBuffer] = await once(peer, 'close');
    assert.equal(code, 1011);
    assert.equal(reasonBuffer.toString('utf8'), 'Server error');
    assert.ok(reasonBuffer.byteLength <= 123);
  },
);

test('a second Review window attaching after personalReady receives existing personal conflicts', (t) => {
  const { binding, emitted, sent } = fixtureBinding(t);
  syncBinding(binding);
  const request = sent.find((message) => message.type === 'personal-projection-get');
  const conflict = { id: 'c-1', key: 'KEY', label: 'KEY', reason: 'merge-conflict' };
  binding.receiveServerMessage({
    type: 'personal-projection',
    requestId: request.requestId,
    revision: 'rev-conflict',
    textBase64: Buffer.from(shared).toString('base64'),
    gitConflicts: [conflict],
  });
  const firstVariants = emitted.findLast((message) => message.type === 'documentVariants');
  assert.ok(firstVariants?.localSelectionRevision);

  const secondEmitted = [];
  const secondClient = {
    kind: 'review',
    clientId: 'review-second',
    reviewCrdt: true,
    compactVariants: true,
    documents: new Map(),
    send: (message) => secondEmitted.push(message),
  };
  binding.attach(secondClient, relativePath, shared);
  const variants = secondEmitted.find((message) => message.type === 'documentVariants');
  assert.ok(variants, 'second Review window should receive documentVariants immediately');
  assert.deepEqual(variants.gitConflicts, [conflict]);
  assert.equal(variants.localSelectionRevision, firstVariants.localSelectionRevision);
  assert.equal(secondClient.documents.get(relativePath).initialised, false);
});

test('large startup frames below 16 MiB still queue concurrent room broadcasts without disconnecting', () => {
  const sent = [];
  const socket = Object.assign(new EventEmitter(), {
    readyState: WebSocket.OPEN,
    bufferedAmount: 0,
    send(value, options, done) {
      this.bufferedAmount += Buffer.byteLength(value);
      sent.push({
        value,
        options,
        complete: () => {
          this.bufferedAmount = Math.max(0, this.bufferedAmount - Buffer.byteLength(value));
          done?.();
        },
      });
    },
    close() {
      assert.fail('Concurrent broadcast during large startup caused an unnecessary disconnect');
    },
  });
  const update = Buffer.alloc(10 * 1024 * 1024);
  const snapshot = ' '.repeat(4 * 1024 * 1024);
  const broadcast = 'x'.repeat(3 * 1024 * 1024);
  assert.equal(sendDocumentSnapshot(socket, update, snapshot), true);
  assert.equal(sendWithBackpressure(socket, broadcast), true);
  assert.equal(sent.length, 1);
  sent[0].complete();
  assert.equal(sent.length, 2);
  sent[1].complete();
  assert.equal(sent.length, 3);
  assert.equal(sent[2].value, broadcast);
  sent[2].complete();
});

test('activateReadView sends activate before restoring workspace view state', async () => {
  const source = await fs.readFile(path.resolve('apps/review/src/app.ts'), 'utf8');
  const match = /function activateReadView\(\): void \{([\s\S]*?)\n\}/u.exec(source);
  assert.ok(match, 'activateReadView should exist in apps/review/src/app.ts');
  const body = match[1];
  const activateIndex = body.indexOf("type: 'activate'");
  const viewReadyIndex = body.indexOf('state.viewReady = true');
  const restoreIndex = body.indexOf('workspaceRuntime.ready()');
  const publishIndex = body.indexOf('presenceController.publish()');
  assert.ok(
    activateIndex >= 0 && viewReadyIndex > activateIndex,
    'activate must be sent before enabling cursor events',
  );
  assert.ok(restoreIndex > viewReadyIndex, 'workspace view restoration must run after activate');
  assert.ok(publishIndex > restoreIndex, 'presence publish must run after restoration');
});
