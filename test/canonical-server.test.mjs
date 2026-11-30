import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import { once } from 'node:events';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { pathToFileURL } from 'node:url';
import { WebSocket } from 'ws';
import * as Y from 'yjs';
import { GitBranchCache } from '../apps/server/src/git-branch-cache.mjs';

const projectRoot = path.resolve(import.meta.dirname, '..');
function git(cwd, ...args) {
  return execFileSync('git', args, { cwd, encoding: 'utf8', windowsHide: true }).trim();
}
async function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}
async function waitForOutput(process, marker) {
  let output = '';
  process.stdout.on('data', (chunk) => {
    output += chunk;
  });
  process.stderr.on('data', (chunk) => {
    output += chunk;
  });
  for (let attempt = 0; attempt < 200; attempt += 1) {
    if (output.includes(marker)) return;
    if (process.exitCode != null) throw new Error(`Server exited early: ${output}`);
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`Timed out waiting for server: ${output}`);
}
async function waitForRecordedMessage(messages, predicate, label, timeoutMilliseconds = 45_000) {
  const deadline = Date.now() + timeoutMilliseconds;
  while (Date.now() < deadline) {
    const message = messages.find(predicate);
    if (message) return message;
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`Timed out waiting for ${label}: ${JSON.stringify(messages, null, 2)}`);
}
async function stopProcess(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  const exited = once(child, 'exit');
  child.kill('SIGTERM');
  const graceful = await Promise.race([
    exited.then(() => true),
    new Promise((resolve) => {
      const timer = setTimeout(() => resolve(false), 10_000);
      timer.unref?.();
    }),
  ]);
  if (!graceful && child.exitCode === null && child.signalCode === null) {
    child.kill('SIGKILL');
    await exited;
  }
}
async function connect(port, head, blob) {
  const document = encodeURIComponent('general-dev:localisation/replace/russian/test.yml');
  const socket = new WebSocket(`ws://127.0.0.1:${port}/?document=${document}&head=${head}&blob=${blob}`);
  const ydoc = new Y.Doc();
  const messages = [];
  socket.on('message', (data, isBinary) => {
    if (isBinary) Y.applyUpdate(ydoc, new Uint8Array(data));
    else messages.push(JSON.parse(data.toString('utf8')));
  });
  await new Promise((resolve, reject) => {
    socket.once('open', resolve);
    socket.once('error', reject);
  });
  const synced = await waitForRecordedMessage(messages, ({ type }) => type === 'synced', 'initial sync');
  return { socket, ydoc, messages, synced };
}

function encodedRelative(position) {
  return Buffer.from(Y.encodeRelativePosition(position)).toString('base64');
}

function reservationText(document, reservation) {
  const text = document.getText('content');
  const start = Y.createAbsolutePositionFromRelativePosition(
    Y.decodeRelativePosition(Buffer.from(reservation.startRelative, 'base64')),
    document,
  );
  const end = Y.createAbsolutePositionFromRelativePosition(
    Y.decodeRelativePosition(Buffer.from(reservation.endRelative, 'base64')),
    document,
  );
  assert.equal(start?.type, text);
  assert.equal(end?.type, text);
  return text.toString().slice(Math.min(start.index, end.index), Math.max(start.index, end.index));
}

test('canonical snapshots preserve the committed bytes when the cache checkout has changed', async (t) => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-canonical-blob-'));
  t.after(async () => {
    assert.equal(path.dirname(root), os.tmpdir());
    await fs.rm(root, { recursive: true, force: true });
  });
  const relativePath = 'localisation/russian/test.yml';
  const source = path.join(root, 'source');
  const origin = path.join(root, 'origin.git');
  await fs.mkdir(path.join(source, 'localisation', 'russian'), { recursive: true });
  const text = 'l_russian:\n KEY:0 "Text"  \n\n';
  await fs.writeFile(path.join(source, relativePath), text);
  git(source, 'init', '-b', 'general-dev');
  git(source, 'config', 'user.name', 'Test');
  git(source, 'config', 'user.email', 'test@example.invalid');
  git(source, 'config', 'core.autocrlf', 'false');
  git(source, 'add', '.');
  git(source, 'commit', '-m', 'canonical');
  git(root, 'clone', '--bare', source, origin);
  const repository = pathToFileURL(origin).href;
  const documentId = 'general-dev:' + relativePath;
  const cache = new GitBranchCache(root, repository);
  await cache.snapshot(documentId);
  await fs.writeFile(path.join(cache.branchDirectory('general-dev'), relativePath), 'damaged checkout');

  const restarted = new GitBranchCache(root, repository);
  const snapshot = await restarted.snapshot(documentId);
  assert.equal(snapshot.text, text);
  assert.equal(snapshot.blob, git(source, 'rev-parse', 'HEAD:' + relativePath));
});

test('server seeds rooms from Git and blocks only an outdated file blob', async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-canonical-server-'));
  let server;
  try {
    const source = path.join(root, 'source');
    const origin = path.join(root, 'origin.git');
    const file = path.join(source, 'localisation', 'replace', 'russian', 'test.yml');
    await fs.mkdir(path.dirname(file), { recursive: true });
    await fs.writeFile(file, 'l_russian:\n canonical: "Git"\n');
    git(source, 'init', '-b', 'general-dev');
    git(source, 'config', 'user.name', 'Test');
    git(source, 'config', 'user.email', 'test@example.invalid');
    git(source, 'add', '.');
    git(source, 'commit', '-m', 'canonical');
    const commit = git(source, 'rev-parse', 'HEAD');
    const blob = git(source, 'rev-parse', 'HEAD:localisation/replace/russian/test.yml');
    git(root, 'clone', '--bare', source, origin);
    const port = await freePort();
    server = spawn(
      process.execPath,
      [
        'apps/server/src/main.mjs',
        '--host',
        '127.0.0.1',
        '--port',
        String(port),
        '--data',
        path.join(root, 'data'),
        '--auth',
        'disabled',
      ],
      {
        cwd: projectRoot,
        env: {
          ...process.env,
          EAW_HUB_GITHUB_REPOSITORY: '',
          EAW_HUB_CANONICAL_REPOSITORY: pathToFileURL(origin).href,
          EAW_HUB_GIT_REFRESH_MILLISECONDS: '250',
        },
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
      },
    );
    await waitForOutput(server, 'listening on');
    const document = encodeURIComponent('general-dev:localisation/replace/russian/test.yml');
    const cli = new WebSocket(`ws://127.0.0.1:${port}/?document=${document}&automation=write`);
    const cliClosed = once(cli, 'close');
    const [reply, binary] = await once(cli, 'message');
    assert.equal(binary, false);
    assert.equal(JSON.parse(reply.toString('utf8')).code, 'DOCUMENT_NOT_INITIALISED');
    await cliClosed;
    const reader = new WebSocket(`ws://127.0.0.1:${port}/?document=${document}&automation=1`);
    const messages = [];
    reader.on('message', (data, isBinary) => {
      if (!isBinary) messages.push(JSON.parse(data.toString('utf8')));
    });
    try {
      const snapshot = await waitForRecordedMessage(messages, ({ type }) => type === 'synced', 'CLI snapshot', 5000);
      assert.equal(snapshot.initialised, false);
      assert.deepEqual(snapshot.history, []);
    } finally {
      reader.terminate();
    }

    const stale = await connect(port, '0'.repeat(40), '1'.repeat(40));
    assert.equal(stale.synced.git.status, 'file-outdated');
    assert.equal(stale.ydoc.getText('content').toString().replaceAll('\r\n', '\n'), 'l_russian:\n canonical: "Git"\n');
    const update = new Y.Doc();
    update.getText('content').insert(0, 'stale overwrite');
    stale.socket.send(Y.encodeStateAsUpdate(update));
    const staleError = await waitForRecordedMessage(
      stale.messages,
      ({ type }) => type === 'error',
      'stale update rejection',
    );
    assert.match(staleError.message, /Git version of this file/u);
    stale.socket.close();
    const branchOnly = await connect(port, '0'.repeat(40), blob);
    assert.equal(branchOnly.synced.git.status, 'branch-outdated');
    branchOnly.socket.close();
    const current = await connect(port, commit, blob);
    assert.equal(current.synced.git.status, 'current');
    const beforeEdit = Y.encodeStateVector(current.ydoc);
    const liveText = current.ydoc.getText('content');
    liveText.delete(0, liveText.length);
    liveText.insert(0, 'l_russian:\n canonical: "Live"\n');
    current.socket.send(Y.encodeStateAsUpdate(current.ydoc, beforeEdit));
    await new Promise((resolve) => setTimeout(resolve, 100));
    const canonicalStart = liveText.toString().indexOf('canonical');
    const reservationCreated = waitForRecordedMessage(
      current.messages,
      ({ type, reservations }) =>
        type === 'reservations' && reservations?.some(({ id }) => id === 'canonical-reservation'),
      'canonical reservation creation',
    );
    current.socket.send(
      JSON.stringify({
        type: 'reservation-create',
        id: 'canonical-reservation',
        assignee: 'Alice',
        createdBy: 'Alice',
        color: '#ff6677',
        initialKeys: ['canonical'],
        startRelative: encodedRelative(Y.createRelativePositionFromTypeIndex(liveText, canonicalStart, -1)),
        endRelative: encodedRelative(Y.createRelativePositionFromTypeIndex(liveText, liveText.length, 0)),
      }),
    );
    await reservationCreated;
    const currentClosed = once(current.socket, 'close');
    current.socket.close();
    await currentClosed;
    await fs.writeFile(file, 'l_russian:\n canonical: "Remote"\n');
    git(source, 'add', '.');
    git(source, 'commit', '-m', 'remote conflict');
    git(source, 'push', origin, 'general-dev');
    const remoteCommit = git(source, 'rev-parse', 'HEAD');
    const remoteBlob = git(source, 'rev-parse', 'HEAD:localisation/replace/russian/test.yml');
    await new Promise((resolve) => setTimeout(resolve, 300));
    const conflicted = await connect(port, remoteCommit, remoteBlob);
    assert.equal(conflicted.synced.git.status, 'conflict');
    assert.deepEqual(
      conflicted.synced.git.conflicts.map(({ key }) => key),
      ['canonical'],
    );
    const refreshedReservations = waitForRecordedMessage(
      conflicted.messages,
      ({ type, reservations }) =>
        type === 'reservations' && reservations?.some(({ id }) => id === 'canonical-reservation'),
      'reservation re-anchor after Git refresh',
    );
    conflicted.socket.send(
      JSON.stringify({
        type: 'git-conflict-resolve',
        key: 'canonical',
        choice: 'external',
        conflictId: conflicted.synced.git.conflicts[0].conflictId,
      }),
    );
    await waitForRecordedMessage(
      conflicted.messages,
      ({ type, status }) => type === 'git-status' && status === 'current',
      'resolved current status',
    );
    for (
      let attempt = 0;
      attempt < 500 && !conflicted.ydoc.getText('content').toString().includes('"Remote"');
      attempt += 1
    ) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    assert.match(conflicted.ydoc.getText('content').toString(), /"Remote"/u);
    const refreshedReservation = (await refreshedReservations).reservations.find(
      ({ id }) => id === 'canonical-reservation',
    );
    assert.match(reservationText(conflicted.ydoc, refreshedReservation), /canonical: "Remote"/u);
    conflicted.socket.close();
  } finally {
    await stopProcess(server);
    await fs.rm(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
  }
});
