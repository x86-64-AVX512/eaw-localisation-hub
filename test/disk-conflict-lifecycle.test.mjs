import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
  checkDiskChange,
  confirmDiskMaterialisation,
  emitExternalConflicts,
  finishExternalMerge,
  reconcileInitialDisk,
  resolveExternalConflict,
} from '../apps/agent/src/disk-reconciliation.mjs';
import { evaluateDiskMerge } from '../apps/server/src/disk-merge.mjs';

function serverMerge(binding, baseText, externalText, personalText, resolutions, initialUnknown) {
  const sharedText = binding.text.toString();
  return {
    stale: false,
    sharedHash: crypto.createHash('sha256').update(sharedText).digest('hex'),
    ...evaluateDiskMerge({
      baseText,
      externalText,
      personalText,
      sharedText,
      resolutions: Object.fromEntries(resolutions),
      initialUnknown,
    }),
  };
}

function localClient(path, state) {
  const sent = [];
  return {
    sent,
    documents: new Map([[path, state]]),
    send(message) {
      sent.push(message);
    },
  };
}

test('unchanged disk polling does not read or persist a large file repeatedly', async () => {
  const temporary = await fs.mkdtemp(path.join(os.tmpdir(), 'eaw-disk-poll-'));
  const absolutePath = path.join(temporary, 'test.yml');
  const text = `l_russian:\n key:0 "${'текст '.repeat(20_000)}"\n`;
  await fs.writeFile(absolutePath, text);
  const state = {
    binding: null,
    diskSignature: '',
    diskBase: text,
    materialisationExpected: null,
    pendingExternal: null,
  };
  const client = localClient(absolutePath, state);
  let reads = 0;
  let persists = 0;
  const binding = {
    ticketId: '',
    closing: false,
    paused: false,
    synced: true,
    gitWritable: true,
    clients: new Set([client]),
    personalText: text,
    hub: { gitOperationInProgress: () => false },
    async readDiskText() {
      reads += 1;
      return text;
    },
    localFileText() {
      return this.personalText;
    },
    persistBaseSnapshot() {
      persists += 1;
    },
  };
  state.binding = binding;
  try {
    await checkDiskChange(binding, client, absolutePath, state);
    await checkDiskChange(binding, client, absolutePath, state);
    await checkDiskChange(binding, client, absolutePath, state);
    assert.equal(reads, 1);
    assert.equal(persists, 1);
  } finally {
    await fs.rm(temporary, { recursive: true, force: true });
  }
});

test('resolved disk conflict is removed from every local view of the file', () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const binding = {
    clients: new Set(),
    personalText: '',
    personalReady: false,
    applyMergedText(text) {
      this.applied = text;
    },
  };
  const firstState = { binding, pendingExternal: {}, diskBase: 'old' };
  const secondState = { binding, pendingExternal: {}, diskBase: 'old' };
  const first = localClient(absolutePath, firstState);
  const second = localClient(absolutePath, secondState);
  binding.clients.add(first);
  binding.clients.add(second);

  finishExternalMerge(binding, first, absolutePath, firstState, 'shared', 'personal', 'done');

  for (const state of [firstState, secondState]) {
    assert.equal(state.pendingExternal, null);
    assert.equal(state.diskBase, 'old');
    assert.equal(state.materialisationExpected, 'personal');
  }
  for (const client of [first, second]) {
    assert.ok(client.sent.some((message) => message.type === 'externalConflictReset' && message.source === 'disk'));
  }
  assert.equal(binding.personalText, 'personal');
  assert.equal(binding.applied, 'shared');
});

test('opening a file never materialises another author shared edits', () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const previousPersonal = 'l_russian:\n mine:0 "Mine"\n other:0 "Git"\n';
  const shared = previousPersonal.replace('other:0 "Git"', 'other:0 "Dogoo"');
  const state = {
    initialReconciled: false,
    hasPersistedBase: true,
    diskBase: previousPersonal,
    mirror: previousPersonal,
    pendingExternal: null,
  };
  const client = localClient(absolutePath, state);
  const binding = {
    ticketId: '',
    clients: new Set([client]),
    personalText: previousPersonal,
    synced: true,
    gitWritable: true,
    personalReady: true,
    text: { toString: () => shared },
    localFileText() {
      return this.personalText;
    },
    applyMergedText(text) {
      this.applied = text;
    },
    persistBaseSnapshot(_state, text) {
      this.persisted = text;
    },
    finishExternalMerge(...args) {
      return finishExternalMerge(this, ...args);
    },
    emitExternalConflicts() {
      throw new Error('unexpected conflict');
    },
  };
  state.binding = binding;

  reconcileInitialDisk(binding, client, absolutePath, state);

  assert.equal(binding.personalText, previousPersonal);
  assert.equal(binding.applied, shared);
  assert.equal(state.diskBase, previousPersonal);
  assert.equal(binding.persisted, previousPersonal);
  assert.equal(
    client.sent.some((message) => message.type === 'saveRequested'),
    false,
  );
});

test('reopening a selected duplicate file does not invent a disk conflict', () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\bar.yml';
  const base = 'l_russian:\n repeated:0 "Git one"\n repeated:0 "Git two"\n';
  const personal = base.replace('"Git one"', '"Mine"');
  const shared = base.replace('"Git two"', '"Other"');
  const state = {
    initialReconciled: false,
    hasPersistedBase: true,
    diskBase: base,
    mirror: personal,
    pendingExternal: null,
  };
  const client = localClient(absolutePath, state);
  const binding = {
    ticketId: '',
    clients: new Set([client]),
    synced: true,
    gitWritable: true,
    personalReady: true,
    text: { toString: () => shared },
    localFileText: () => personal,
    applyMergedText(text) {
      assert.equal(text, shared);
    },
    persistBaseSnapshot(_state, text) {
      assert.equal(text, personal);
    },
    emitExternalConflicts() {
      throw new Error('unexpected conflict');
    },
  };
  state.binding = binding;
  reconcileInitialDisk(binding, client, absolutePath, state);
  assert.equal(state.pendingExternal, null);
  assert.equal(state.diskBase, personal);
});

test('opening a file repairs a previously materialised foreign shared edit', async () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const personal = 'l_russian:\n mine:0 "Mine"\n other:0 "Git"\n';
  const leaked = personal.replace('other:0 "Git"', 'other:0 "Dogoo"');
  const state = {
    initialReconciled: false,
    hasPersistedBase: true,
    diskBase: leaked,
    mirror: leaked,
    pendingExternal: null,
  };
  const client = localClient(absolutePath, state);
  const binding = {
    ticketId: '',
    clients: new Set([client]),
    personalText: personal,
    personalReady: true,
    synced: true,
    gitWritable: true,
    text: { toString: () => leaked },
    localFileText() {
      return this.personalText;
    },
    applyMergedText(text) {
      this.applied = text;
    },
    finishExternalMerge(...args) {
      return finishExternalMerge(this, ...args);
    },
    requestDiskMergeCheck(...args) {
      return Promise.resolve(serverMerge(this, ...args));
    },
    emitExternalConflicts() {
      throw new Error('unexpected conflict');
    },
  };
  state.binding = binding;

  reconcileInitialDisk(binding, client, absolutePath, state);
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(binding.personalText, personal);
  assert.doesNotMatch(binding.personalText, /Dogoo/u);
  assert.equal(binding.applied, leaked);
  assert.equal(state.diskBase, leaked);
  assert.equal(state.materialisationExpected, personal);
  assert.equal(
    client.sent.some((message) => message.type === 'saveRequested'),
    true,
  );
});

test('external disk edits join the shared document without copying foreign edits into the personal file', async () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const previousPersonal = 'l_russian:\n mine:0 "Mine"\n other:0 "Git"\n';
  const external = previousPersonal.replace('mine:0 "Mine"', 'mine:0 "Local"');
  const shared = previousPersonal.replace('other:0 "Git"', 'other:0 "Dogoo"');
  const expectedShared = external.replace('other:0 "Git"', 'other:0 "Dogoo"');
  const state = {
    diskBase: previousPersonal,
    pendingExternal: null,
    binding: null,
    materialisationExpected: null,
    materialisationDeadline: 0,
    materialisationMismatch: null,
  };
  const client = localClient(absolutePath, state);
  const binding = {
    ticketId: '',
    paused: false,
    synced: true,
    gitWritable: true,
    clients: new Set([client]),
    personalText: previousPersonal,
    personalReady: true,
    text: { toString: () => shared },
    hub: { gitOperationInProgress: () => false },
    async readDiskText() {
      return external;
    },
    localFileText() {
      return this.personalText;
    },
    applyMergedText(text) {
      this.applied = text;
    },
    persistBaseSnapshot() {},
    finishExternalMerge(...args) {
      return finishExternalMerge(this, ...args);
    },
    requestDiskMergeCheck(...args) {
      return Promise.resolve(serverMerge(this, ...args));
    },
    emitExternalConflicts() {
      throw new Error('unexpected conflict');
    },
  };
  state.binding = binding;

  await checkDiskChange(binding, client, absolutePath, state);

  assert.equal(binding.applied, expectedShared);
  assert.equal(binding.personalText, external);
  assert.doesNotMatch(binding.personalText, /Dogoo/u);
  assert.equal(state.diskBase, external);
  assert.equal(state.materialisationExpected, external);
});

test('disk conflict is hidden until the server confirms it', async () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const base = 'l_russian:\n repeated:0 "One"\n repeated:0 "Two"\n';
  const shared = base.replace('"One"', '"Shared"');
  const external = base.replace('"One"', '"Disk"');
  const state = { diskBase: base, pendingExternal: null, binding: null, materialisationExpected: null };
  const client = localClient(absolutePath, state);
  let answer;
  let requestStarted;
  const requested = new Promise((resolve) => {
    requestStarted = resolve;
  });
  const binding = {
    ticketId: '',
    closing: false,
    paused: false,
    synced: true,
    gitWritable: true,
    clients: new Set([client]),
    text: { toString: () => shared },
    hub: { gitOperationInProgress: () => false, readGitHeadText: () => base },
    async readDiskText() {
      return external;
    },
    localFileText() {
      return base;
    },
    requestDiskMergeCheck() {
      requestStarted();
      return new Promise((resolve) => {
        answer = resolve;
      });
    },
    emitExternalConflicts(target, file, targetState) {
      return emitExternalConflicts(this, target, file, targetState);
    },
  };
  state.binding = binding;
  const checking = checkDiskChange(binding, client, absolutePath, state);
  await requested;
  assert.ok(state.pendingExternal);
  assert.equal(
    client.sent.some(({ type }) => type === 'externalConflict'),
    false,
  );
  answer(serverMerge(binding, base, external, base, new Map()));
  await checking;
  assert.deepEqual(
    client.sent.filter(({ type }) => type === 'externalConflict').map(({ key }) => key),
    ['occ:1:repeated'],
  );
});

test('a full Git rollback changes only the personal projection', async () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const git = 'l_russian:\n mine:0 "Git"\n other:0 "Git"\n';
  const personal = git.replace('mine:0 "Git"', 'mine:0 "Mine"');
  const shared = personal.replace('other:0 "Git"', 'other:0 "Dogoo"');
  const state = {
    diskBase: personal,
    pendingExternal: null,
    binding: null,
    materialisationExpected: null,
    materialisationDeadline: 0,
    materialisationMismatch: null,
  };
  const client = localClient(absolutePath, state);
  const binding = {
    relativePath: 'localisation/russian/test.yml',
    ticketId: '',
    paused: false,
    synced: true,
    gitWritable: true,
    clients: new Set([client]),
    personalText: personal,
    text: { toString: () => shared },
    hub: {
      gitOperationInProgress: () => false,
      readGitHeadText: () => git,
    },
    async readDiskText() {
      return git;
    },
    localFileText() {
      return this.personalText;
    },
    replacePersonalDocument(text) {
      this.personalText = text;
      this.replaced = text;
    },
    applyMergedText(text) {
      this.applied = text;
    },
    persistBaseSnapshot(_state, text) {
      this.persisted = text;
    },
  };
  state.binding = binding;

  await checkDiskChange(binding, client, absolutePath, state);

  assert.equal(binding.replaced, git);
  assert.equal(binding.applied, undefined, 'shared document must remain untouched');
  assert.equal(binding.text.toString(), shared);
  assert.equal(state.diskBase, git);
  assert.match(client.sent.find(({ type }) => type === 'notice').message, /только к вашему локальному файлу/u);
});

test('a Git rollback is detected immediately after Review materialisation', async () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const git = 'l_russian:\n mine:0 "Git"\n';
  const personal = git.replace('"Git"', '"Mine"');
  const state = {
    diskBase: git,
    pendingExternal: null,
    binding: null,
    materialisationExpected: personal,
    materialisationDeadline: Date.now() + 5000,
    materialisationMismatch: null,
    basePersistPromise: Promise.resolve(),
  };
  const client = localClient(absolutePath, state);
  const binding = {
    relativePath: 'localisation/russian/test.yml',
    ticketId: '',
    paused: false,
    synced: true,
    gitWritable: true,
    clients: new Set([client]),
    personalText: personal,
    text: { toString: () => personal },
    baseWrites: new Set(),
    hub: {
      gitOperationInProgress: () => false,
      readGitHeadText: () => git,
      saveBaseSnapshot: async () => {},
    },
    async readDiskText() {
      return git;
    },
    localFileText() {
      return this.personalText;
    },
    replacePersonalDocument(text) {
      this.personalText = text;
      this.replaced = text;
    },
    persistBaseSnapshot(target, text) {
      this.persisted = { target, text };
    },
    scheduleDiskCheck() {},
  };
  state.binding = binding;

  confirmDiskMaterialisation(binding, absolutePath, state, personal);
  await checkDiskChange(binding, client, absolutePath, state);
  await checkDiskChange(binding, client, absolutePath, state);

  assert.equal(binding.replaced, git);
  assert.equal(state.diskBase, git);
  assert.equal(binding.text.toString(), personal, 'shared document must remain untouched');
});

test('disk conflict resolver ignores explicitly canonical conflicts', () => {
  const absolutePath = 'C:\\repo\\localisation\\russian\\test.yml';
  const state = { pendingExternal: {}, binding: null };
  const client = localClient(absolutePath, state);
  const binding = {
    requireState: () => state,
  };
  state.binding = binding;
  assert.equal(
    resolveExternalConflict(binding, client, absolutePath, {
      source: 'canonical',
      key: 'key',
      choice: 'external',
    }),
    false,
  );
});
