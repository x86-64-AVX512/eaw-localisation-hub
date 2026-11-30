import crypto from 'node:crypto';
import fs from 'node:fs';
import fsPromises from 'node:fs/promises';
import path from 'node:path';
import process from 'node:process';
import { Buffer } from 'node:buffer';
import {
  DISPLAY_VERSION,
  PROTOCOL_VERSION,
  PROTOCOL_NAME,
  PROTOCOL_ABBREVIATION,
} from '../../../packages/shared/src/constants.mts';
import { normaliseTrackedPath, withoutUtf8Bom } from '../../../packages/shared/src/text.mts';
import { DocumentBinding } from './document-binding.mjs';
import { mutateDiscussion, rejectDiscussionRequest } from './discussion-actions.mjs';
import * as ticketContext from './git-ticket-context.mts';
import { TicketWorkflow } from './ticket-workflow.mjs';
import { KeyReplacementWorkflow } from './key-replacement-workflow.mjs';
import { resolveReviewAnchors } from './review-document.mjs';
import { requestAgentJson, SLOW_SERVER_OPERATION_MILLISECONDS } from './agent-http.mjs';
import { REVIEW_LOGIN_REQUIRED, watchAgentSession } from './agent-session.mjs';
import { transitionWorkspace } from './workspace-transition.mjs';
import { runGitAsync, runGitSync } from './git-executable.mts';
import { DiffCache } from './diff-cache.mjs';
import { documentControlAllowed } from '../../../packages/shared/src/document-permissions.mts';

function gitPath(repository, relative) {
  const result = runGitSync(['rev-parse', '--git-path', relative], {
    cwd: repository,
    encoding: 'utf8',
    windowsHide: true,
  });
  return result.status === 0 && result.stdout.trim() ? path.resolve(repository, result.stdout.trim()) : '';
}

function removeLegacyCommitGuard(repository) {
  const hook = gitPath(repository, 'hooks/pre-commit');
  if (!hook) return;
  let owned = false;
  try {
    owned = fs.readFileSync(hook, 'utf8').includes('EaW Localisation Hub mixed-author guard');
  } catch {}
  if (!owned) return;
  const backup = gitPath(repository, 'hooks/pre-commit.eaw-hub-original');
  try {
    fs.unlinkSync(hook);
    if (backup && fs.existsSync(backup)) fs.renameSync(backup, hook);
    const stateDirectory = gitPath(repository, 'eaw-hub');
    for (const name of ['mixed-files.txt', 'allow-mixed-once']) {
      const target = stateDirectory ? path.join(stateDirectory, name) : '';
      if (target && fs.existsSync(target)) fs.unlinkSync(target);
    }
    console.log('[agent] removed obsolete mixed-author commit guard');
  } catch {
    console.warn('[agent] could not remove obsolete mixed-author commit guard');
  }
}

export class AgentHub {
  constructor(options) {
    this.options = options;
    this.requestController = new AbortController();
    this.diffCache = new DiffCache(path.join(options.state, 'diff-cache'));
    this.clients = new Set();
    this.clientsById = new Map();
    this.presenceClientId = `agent-presence-${process.pid}-${crypto.randomUUID()}`;
    this.documents = new Map();
    this.identity = null;
    this.reviewAccess = 'unknown';
    this.serverSupportsCli = null;
    this.sessionRevision = 0;
    this.sessionSocket = null;
    this.sessionExpiryTimer = null;
    this.sessionWatchUnsupported = false;
    /** @type {(() => void) | null} */
    this.onReviewAccessLost = null;
    this.directory = [];
    this.ticketWorkflow = new TicketWorkflow(this);
    this.keyReplacementWorkflow = new KeyReplacementWorkflow(this);
    this.workspaceBlocked = false;
    this.workspaceTransitioning = false;
    this.workspaceTransitionPromise = null;
    this.detectedWorkspace = options.workspace;
    this.workspaceObservationCount = 0;
    this.branchWatcher = null;
    this.branchDebounce = null;
    this.gitIndexPath = '';
    this.gitIndexLock = '';
    this.repositoryUpdating = false;
    /** @type {import('./repository-sync.mjs').RepositorySync | null} */
    this.repositorySync = null;
    this.repositoryEditEpoch = 0;
    /** @type {Map<string, Map<symbol, { expiresAt: number, closeReason: string }>>} */
    this.ticketRemovals = new Map();
    this.accountRefreshTimer = setInterval(() => {
      const rereadCredential =
        this.reviewAccess === 'denied' && performance.now() - (this.lastCredentialReadAt ?? -Infinity) >= 60_000;
      const ready = rereadCredential ? this.reloadReviewCredential() : this.refreshAccountStatus();
      ready.catch(() => {});
    }, 15_000);
    this.accountRefreshTimer.unref();
    this.gitCommit = this.currentDocumentGitCommit();
    this.gitCommitPollError = '';
    this.gitCommitTimer = setInterval(
      () =>
        this.checkGitCommitChange().then(
          () => {
            this.gitCommitPollError = '';
          },
          (error) => {
            const message = String(error?.message ?? error);
            if (message !== this.gitCommitPollError) console.error(`[agent] Git polling failed: ${message}`);
            this.gitCommitPollError = message;
          },
        ),
      3_000,
    );
    this.gitCommitTimer.unref();
    removeLegacyCommitGuard(this.options.repo);
    this.startBranchWatcher();
    this.refreshAccountStatus().catch(() => {});
  }

  updateIdentity(identity) {
    const displayName = String(identity?.displayName ?? '').trim();
    if (!displayName) return;
    const trainingProgressConfirmed =
      this.identity?.trainingProgressConfirmed === true || Object.hasOwn(identity, 'trainingProgress');
    const trainingProgress = { ...(this.identity?.trainingProgress ?? {}) };
    for (const [segmentId, revision] of Object.entries(identity.trainingProgress ?? {})) {
      trainingProgress[segmentId] = Math.max(Number(trainingProgress[segmentId] ?? 0), Number(revision ?? 0));
    }
    this.identity = {
      id: String(identity.id ?? ''),
      displayName,
      roles: Array.isArray(identity.roles) ? [...identity.roles] : [],
      avatarBase64: String(identity.avatarBase64 ?? ''),
      temporaryPassword: identity.temporaryPassword === true,
      // An empty value means that the server has not confirmed the account state yet.
      // Never turn a delayed/failed /api/auth/me request into a false recovery warning.
      recoveryStatus: String(identity.recoveryStatus ?? ''),
      // A delayed account refresh must never roll back progress saved by a newer request.
      trainingProgress,
      // WebSocket room identity is intentionally compact and has no progress.
      // Only a full authenticated account response can confirm this field.
      trainingProgressConfirmed,
    };
    this.options.user = displayName;
    for (const client of this.clients) {
      if (client.authenticated) this.sendAgentHello(client);
    }
  }

  isLocalPresenceId(clientId) {
    return clientId === this.presenceClientId || this.clientsById.has(clientId);
  }

  sendAgentHello(client) {
    client.send({
      type: 'agentHello',
      documentReadyOnReconnect: true,
      version: DISPLAY_VERSION,
      protocol: PROTOCOL_VERSION,
      protocolName: PROTOCOL_NAME,
      protocolAbbreviation: PROTOCOL_ABBREVIATION,
      user: this.options.user,
      color: this.options.color,
      workspace: this.options.workspace,
      roles: this.identity?.roles ?? [],
      userId: this.identity?.id ?? '',
      avatarBase64: this.identity?.avatarBase64 ?? '',
      temporaryPassword: this.identity?.temporaryPassword === true,
      recoveryStatus: this.identity?.recoveryStatus ?? '',
      trainingProgress: this.identity?.trainingProgress ?? {},
      // An empty progress map is meaningful only after /api/auth/me or another
      // authenticated server response has supplied the account identity.
      trainingProgressConfirmed: this.identity?.trainingProgressConfirmed === true,
      serverVersion: this.serverVersion ?? '',
      draftScope: crypto
        .createHash('sha256')
        .update(JSON.stringify([this.options.server, this.options.repo]))
        .digest('hex'),
    });
  }

  updateDirectory(users) {
    this.directory = (Array.isArray(users) ? users : [])
      .map((user) => ({
        id: String(user.id ?? ''),
        displayName: String(user.displayName ?? '').trim(),
        color: String(user.color ?? '#6aa9ff'),
        avatarBase64: String(user.avatarBase64 ?? ''),
      }))
      .filter((user) => user.displayName);
    const self = this.directory.find((user) => user.id === this.identity?.id);
    if (self) this.identity.avatarBase64 = self.avatarBase64;
    for (const binding of this.documents.values()) {
      binding.emitReservationTargets();
      binding.reviewRevision += 1;
      binding.emitReview();
      binding.emitPresences();
    }
  }

  baseSnapshotPath(relativePath) {
    const normaliseIdentity = (value) =>
      process.platform === 'win32' ? path.resolve(value).toLowerCase() : path.resolve(value);
    const repositoryHash = crypto
      .createHash('sha256')
      .update(normaliseIdentity(this.options.repo))
      .digest('hex')
      .slice(0, 20);
    const workspaceHash = crypto.createHash('sha256').update(this.options.workspace).digest('hex').slice(0, 16);
    const fileHash = crypto.createHash('sha256').update(relativePath).digest('hex');
    return path.join(this.options.state, 'merge-bases', repositoryHash, workspaceHash, `${fileHash}.json`);
  }

  personalModePath(relativePath) {
    return this.baseSnapshotPath(relativePath).replace(
      `${path.sep}merge-bases${path.sep}`,
      `${path.sep}personal-modes${path.sep}`,
    );
  }

  personalSelectionPath(relativePath) {
    return this.baseSnapshotPath(relativePath).replace(
      `${path.sep}merge-bases${path.sep}`,
      `${path.sep}personal-selections${path.sep}`,
    );
  }

  loadPersonalSelection(relativePath) {
    try {
      const value = JSON.parse(fs.readFileSync(this.personalSelectionPath(relativePath), 'utf8'));
      if (
        value.schema !== 1 ||
        value.relativePath !== relativePath ||
        typeof value.gitHash !== 'string' ||
        typeof value.textBase64 !== 'string'
      )
        return null;
      return { gitHash: value.gitHash, text: Buffer.from(value.textBase64, 'base64').toString('utf8') };
    } catch (error) {
      if (error.code !== 'ENOENT') console.warn('[agent] invalid personal selection ignored');
      return null;
    }
  }

  savePersonalSelection(relativePath, gitText, text) {
    const target = this.personalSelectionPath(relativePath);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    const temporary = `${target}.${crypto.randomUUID()}.tmp`;
    try {
      fs.writeFileSync(
        temporary,
        `${JSON.stringify({
          schema: 1,
          relativePath,
          gitHash: crypto.createHash('sha256').update(gitText).digest('hex'),
          textBase64: Buffer.from(text, 'utf8').toString('base64'),
        })}\n`,
        { flag: 'wx', mode: 0o600 },
      );
      fs.renameSync(temporary, target);
    } finally {
      try {
        fs.unlinkSync(temporary);
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
      }
    }
  }

  clearPersonalSelection(relativePath) {
    try {
      fs.unlinkSync(this.personalSelectionPath(relativePath));
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }

  pendingDocumentUpdatePath(documentId) {
    const digest = crypto
      .createHash('sha256')
      .update(JSON.stringify([path.resolve(this.options.repo), this.options.server, documentId]))
      .digest('hex');
    return path.join(this.options.state, 'pending-document-updates', `${digest}.update`);
  }

  loadPendingDocumentUpdate(documentId) {
    try {
      return fs.readFileSync(this.pendingDocumentUpdatePath(documentId));
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      return null;
    }
  }

  savePendingDocumentUpdate(documentId, update) {
    const target = this.pendingDocumentUpdatePath(documentId);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    const temporary = `${target}.${crypto.randomUUID()}.tmp`;
    try {
      fs.writeFileSync(temporary, update, { flag: 'wx', mode: 0o600 });
      fs.renameSync(temporary, target);
    } finally {
      try {
        fs.unlinkSync(temporary);
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
      }
    }
  }

  // For a room this user asked the server to delete: nothing is left to retry.
  discardPendingDocumentUpdate(documentId) {
    try {
      fs.unlinkSync(this.pendingDocumentUpdatePath(documentId));
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }

  // The server closes the ticket's rooms before its HTTP reply arrives, so the
  // intent is recorded first. Returns a function that withdraws it on failure.
  expectTicketRemoval(documentIds, closeReason, now = Date.now()) {
    for (const [id, requests] of this.ticketRemovals) {
      for (const [token, request] of requests) if (request.expiresAt <= now) requests.delete(token);
      if (!requests.size) this.ticketRemovals.delete(id);
    }
    const token = Symbol('ticket-removal');
    const ids = [...new Set(documentIds)];
    for (const id of ids) {
      const requests = this.ticketRemovals.get(id) ?? new Map();
      requests.set(token, { expiresAt: now + 60_000, closeReason });
      this.ticketRemovals.set(id, requests);
    }
    // Failure of an older request must not withdraw a newer request's intent.
    return () => {
      for (const id of ids) {
        const requests = this.ticketRemovals.get(id);
        requests?.delete(token);
        if (requests && !requests.size) this.ticketRemovals.delete(id);
      }
    };
  }

  consumeTicketRemoval(documentId, closeReason, now = Date.now()) {
    const requests = this.ticketRemovals?.get(documentId);
    // A later incarnation of this room must not inherit an earlier removal.
    this.ticketRemovals?.delete(documentId);
    return [...(requests?.values() ?? [])].some(
      (request) => request.expiresAt > now && request.closeReason === closeReason,
    );
  }

  clearPendingDocumentUpdate(documentId, expectedUpdate) {
    const target = this.pendingDocumentUpdatePath(documentId);
    try {
      const current = fs.readFileSync(target);
      if (!current.equals(expectedUpdate)) return false;
      fs.unlinkSync(target);
      return true;
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      return false;
    }
  }

  loadPersonalMode(relativePath) {
    try {
      const value = JSON.parse(fs.readFileSync(this.personalModePath(relativePath), 'utf8'));
      return value.relativePath === relativePath && value.mode === 'git' ? 'git' : 'mine';
    } catch {
      return 'mine';
    }
  }

  async savePersonalMode(relativePath, mode) {
    const target = this.personalModePath(relativePath);
    await fsPromises.mkdir(path.dirname(target), { recursive: true });
    await fsPromises.writeFile(target, `${JSON.stringify({ schema: 1, relativePath, mode })}\n`, 'utf8');
  }

  loadBaseSnapshot(relativePath) {
    const snapshotPath = this.baseSnapshotPath(relativePath);
    try {
      const snapshot = JSON.parse(fs.readFileSync(snapshotPath, 'utf8'));
      if (snapshot.schema !== 1 || snapshot.relativePath !== relativePath) return null;
      return {
        text: Buffer.from(String(snapshot.textBase64 ?? ''), 'base64').toString('utf8'),
        savedAt: snapshot.savedAt,
      };
    } catch (error) {
      if (error.code !== 'ENOENT') {
        console.warn('[agent] invalid merge base ignored');
      }
      return null;
    }
  }

  async saveBaseSnapshot(relativePath, text) {
    const snapshotPath = this.baseSnapshotPath(relativePath);
    await fsPromises.mkdir(path.dirname(snapshotPath), { recursive: true });
    await fsPromises.writeFile(
      snapshotPath,
      `${JSON.stringify({
        schema: 1,
        repository: this.options.repo,
        workspace: this.options.workspace,
        relativePath,
        savedAt: new Date().toISOString(),
        textBase64: Buffer.from(text, 'utf8').toString('base64'),
      })}\n`,
      'utf8',
    );
  }

  startBranchWatcher() {
    if (this.options.workspaceExplicit) return;
    const gitPath = runGitSync(['rev-parse', '--git-path', 'HEAD'], {
      cwd: this.options.repo,
      encoding: 'utf8',
      windowsHide: true,
    });
    if (gitPath.status !== 0 || !gitPath.stdout.trim()) return;
    const headPath = path.resolve(this.options.repo, gitPath.stdout.trim());
    const indexLock = runGitSync(['rev-parse', '--git-path', 'index.lock'], {
      cwd: this.options.repo,
      encoding: 'utf8',
      windowsHide: true,
    });
    this.gitIndexLock =
      indexLock.status === 0 && indexLock.stdout.trim() ? path.resolve(this.options.repo, indexLock.stdout.trim()) : '';
    const indexPath = runGitSync(['rev-parse', '--git-path', 'index'], {
      cwd: this.options.repo,
      encoding: 'utf8',
      windowsHide: true,
    });
    this.gitIndexPath =
      indexPath.status === 0 && indexPath.stdout.trim() ? path.resolve(this.options.repo, indexPath.stdout.trim()) : '';
    try {
      this.branchWatcher = fs.watch(path.dirname(headPath), { persistent: false }, (_event, filename) => {
        if (filename && String(filename).toLowerCase() !== path.basename(headPath).toLowerCase()) return;
        if (this.branchDebounce) clearTimeout(this.branchDebounce);
        this.branchDebounce = setTimeout(() => {
          this.branchDebounce = null;
          this.checkWorkspaceChange();
        }, 200);
      });
      this.branchWatcher.on('error', (error) => {
        console.error('[agent] Git branch watcher failed');
      });
    } catch (error) {
      console.error('[agent] could not watch Git branch');
    }
  }

  currentGitWorkspace() {
    const branch = runGitSync(['branch', '--show-current'], {
      cwd: this.options.repo,
      encoding: 'utf8',
      windowsHide: true,
    });
    if (branch.status === 0 && branch.stdout.trim()) return branch.stdout.trim();
    return '';
  }

  currentGitCommit() {
    return ticketContext.currentGitCommit(this.options.repo);
  }

  currentGitCommitAsync() {
    return ticketContext.currentGitCommitAsync(this.options.repo);
  }

  readGitHeadText(relativePath) {
    const shown = runGitSync(['show', `HEAD:${relativePath}`], {
      cwd: this.options.repo,
      encoding: 'utf8',
      windowsHide: true,
      maxBuffer: 16 * 1024 * 1024,
    });
    if (shown.status !== 0) throw new Error('Файл отсутствует в текущей Git-версии (HEAD).');
    return withoutUtf8Bom(shown.stdout);
  }

  currentDocumentGitCommit() {
    try {
      return this.currentGitCommit();
    } catch {
      return '';
    }
  }

  gitCheckoutObservation() {
    let indexFingerprint = 'missing';
    try {
      const stat = fs.statSync(this.gitIndexPath);
      indexFingerprint = `${stat.size}:${stat.mtimeMs}`;
    } catch {}
    return {
      workspace: this.currentGitWorkspace(),
      commit: this.currentDocumentGitCommit(),
      locked: Boolean(this.gitIndexLock && fs.existsSync(this.gitIndexLock)),
      indexFingerprint,
    };
  }

  async checkGitCommitChange() {
    if (this.closing || this.workspaceTransitioning || this.repositoryUpdating || this.gitCommitCheckPending) return;
    this.gitCommitCheckPending = true;
    // Repository sync polls on the same period and must wait for this check
    // instead of reading its in-flight flag as an unconfirmed Review change.
    let settle;
    this.gitCommitCheckSettled = new Promise((resolve) => {
      settle = resolve;
    });
    try {
      if (!this.options.workspaceExplicit) {
        const branch = await runGitAsync(['branch', '--show-current'], { cwd: this.options.repo });
        const workspace = branch.status === 0 ? branch.stdout.trim() : '';
        if (!workspace || this.closing || this.workspaceTransitioning) return;
        if (workspace !== this.options.workspace) {
          this.checkWorkspaceChange(workspace);
          return;
        }
      }
      const result = await runGitAsync(['rev-parse', 'HEAD'], { cwd: this.options.repo });
      const commit = result.status === 0 ? result.stdout.trim().toLowerCase() : '';
      if (
        this.closing ||
        this.workspaceTransitioning ||
        !/^[0-9a-f]{40,64}$/u.test(commit) ||
        commit === this.gitCommit
      )
        return;
      this.gitCommit = commit;
      for (const binding of this.documents.values()) binding.reconnectForGitHead();
    } finally {
      this.gitCommitCheckPending = false;
      settle();
    }
  }

  async ticketRequest(route, options = {}) {
    // Ticket writes upload file texts and do Git work before the server answers. Reads
    // keep the short header deadline; their bodies only time out when stalled.
    const write = (options.method ?? 'GET') !== 'GET';
    return this.authRequest(
      route,
      write ? { timeoutMilliseconds: SLOW_SERVER_OPERATION_MILLISECONDS, ...options } : options,
    );
  }

  async assertCanonicalGitHead() {
    const branch = encodeURIComponent(this.options.workspace);
    const canonical = await this.authRequest(`/api/git/head?branch=${branch}`, { method: 'GET' });
    if (canonical.disabled) return canonical;
    const local = this.currentGitCommit();
    if (canonical.commit !== local) {
      throw new Error('Локальная Git-ветка устарела. Сначала обновите её через GitHub Desktop.');
    }
    return canonical;
  }

  async ticketBootstrap(ticketId, relativePath) {
    return ticketContext.ticketBootstrap(this, ticketId, relativePath);
  }

  async englishOriginal(key, ticketId = '', signal) {
    return ticketContext.englishOriginal(this, key, ticketId, signal);
  }

  gitOperationInProgress() {
    return (
      this.repositoryUpdating ||
      this.workspaceTransitioning ||
      Boolean(this.gitIndexLock && fs.existsSync(this.gitIndexLock))
    );
  }

  checkWorkspaceChange(observedWorkspace = '') {
    if (this.options.workspaceExplicit || this.workspaceTransitioning || this.repositoryUpdating) return;
    const workspace = observedWorkspace || this.currentGitWorkspace();
    if (!workspace || workspace === this.options.workspace) {
      this.detectedWorkspace = this.options.workspace;
      this.workspaceObservationCount = 0;
      return;
    }
    if (workspace !== this.detectedWorkspace) {
      this.detectedWorkspace = workspace;
      this.workspaceObservationCount = 1;
      return;
    }
    this.workspaceObservationCount += 1;
    if (this.workspaceObservationCount < 2) return;
    this.workspaceObservationCount = 0;
    this.workspaceTransitioning = true;
    this.detectedWorkspace = workspace;
    console.warn('[agent] Git workspace changed; rebinding documents');
    this.workspaceTransitionPromise = transitionWorkspace(this, workspace)
      .catch((error) => {
        console.error('[agent] Git workspace transition failed');
        for (const client of this.clients)
          client.send({
            type: 'error',
            code: 'branch-switch-failed',
            message: `Не удалось переключить совместные документы на ветку ${workspace}: ${error.message}`,
          });
      })
      .finally(() => {
        this.workspaceTransitioning = false;
        this.workspaceTransitionPromise = null;
      });
  }

  receiveClientMessage(client, message) {
    if (client.kind === 'review' && this.reviewAccess === 'denied') return;
    // Opening/closing files changes the set of rooms checked by preflight.
    if (message.type === 'open' || message.type === 'close') this.repositoryEditEpoch += 1;
    if (message.type === 'recoveryIssue') {
      this.issueRecoveryCode(client).catch(() =>
        client.send({
          type: 'error',
          message: 'Не удалось выпустить код восстановления.',
        }),
      );
      return;
    }
    if (message.type === 'recoveryConfirm') {
      this.confirmRecoveryCode(client, message.recoveryCode).catch(() =>
        client.send({
          type: 'error',
          message: 'Не удалось подтвердить сохранение кода восстановления.',
        }),
      );
      return;
    }
    if (message.type === 'recoveryDiscard') {
      this.discardRecoveryCode(client).catch(() =>
        client.send({
          type: 'error',
          message: 'Не удалось аннулировать несохранённый код.',
        }),
      );
      return;
    }
    if (this.workspaceTransitioning) {
      this.workspaceTransitionPromise?.then(() => {
        if (!client.closed) this.receiveClientMessage(client, message);
      });
      return;
    }
    if (message.type === 'open') {
      const absolutePath = path.resolve(String(message.path));
      let relativePath;
      try {
        relativePath = normaliseTrackedPath(this.options.repo, absolutePath);
      } catch {
        client.ignoredDocuments ??= new Set();
        client.ignoredDocuments.add(absolutePath);
        return;
      }
      client.ignoredDocuments?.delete(absolutePath);
      client.workspaceUnavailableDocuments?.delete(absolutePath);
      const ticketId = String(message.ticketId ?? '');
      if (ticketId && !/^[0-9a-f-]{36}$/u.test(ticketId)) throw new Error('Invalid ticket id');
      const namespace = ticketId ? `ticket-${ticketId}` : this.options.workspace;
      const documentId = `${namespace}:${relativePath}`;
      let binding = this.documents.get(documentId);
      if (!binding) {
        binding = new DocumentBinding(this, documentId, relativePath, ticketId);
        this.documents.set(documentId, binding);
      }
      const initialText = Buffer.from(message.textBase64 ?? '', 'base64').toString('utf8');
      binding.attach(client, absolutePath, initialText);
      return;
    }

    const absolutePath = path.resolve(String(message.path ?? ''));
    const state = client.documents.get(absolutePath);
    if (!state && message.type === 'close') {
      client.workspaceUnavailableDocuments?.delete(absolutePath);
    }
    if (!state && client.ignoredDocuments?.has(absolutePath)) {
      if (message.type === 'activate') {
        if (client.activeDocumentPath && client.activeDocumentPath !== absolutePath) {
          client.documents.get(client.activeDocumentPath)?.binding.deactivatePresence(client);
        }
        client.activeDocumentPath = absolutePath;
      } else if (message.type === 'deactivate' && client.activeDocumentPath === absolutePath) {
        client.activeDocumentPath = null;
      } else if (message.type === 'close') {
        if (client.activeDocumentPath === absolutePath) client.activeDocumentPath = null;
        client.ignoredDocuments.delete(absolutePath);
      }
      return;
    }
    if (!state && ['activate', 'deactivate', 'cursor', 'close', 'edit', 'snapshot'].includes(message.type)) return;
    if (!state) throw new Error(`Review has not opened ${absolutePath}`);
    // Activation belongs to the local connection, even when old CRDT cursor
    // anchors cannot be resolved in a fresh binding after the Agent restarts.
    if (message.type === 'activate') {
      if (client.activeDocumentPath && client.activeDocumentPath !== absolutePath) {
        client.documents.get(client.activeDocumentPath)?.binding.deactivatePresence(client);
      }
      client.activeDocumentPath = absolutePath;
    }
    if (message.reviewAnchors) {
      const anchoredCommand = message;
      message = resolveReviewAnchors(state.binding, client, message);
      if (!message) {
        rejectDiscussionRequest(
          client,
          absolutePath,
          anchoredCommand,
          'Привязка комментария больше недоступна. Выберите место ещё раз.',
        );
        if (anchoredCommand.type === 'reservationUpdate')
          client.send({
            type: 'reservationUpdateResult',
            path: absolutePath,
            id: anchoredCommand.id,
            requestId: anchoredCommand.requestId,
            status: 'error',
            message: 'Выделенный текст изменился. Выделите новый диапазон брони ещё раз.',
          });
        client.send({
          type: 'notice',
          path: absolutePath,
          message: 'Выделенный текст изменился. Повторите действие на актуальной версии.',
        });
        return;
      }
      state.mirror = state.binding.text.toString();
    }
    const gitMutations = new Set([
      'edit',
      'snapshot',
      'reviewUpdate',
      'undo',
      'redo',
      'reservationCreate',
      'reservationDeleteAt',
      'reservationDelete',
      'reservationUpdate',
      'commentCreate',
      'commentReply',
      'commentStatus',
      'commentDelete',
      'discussionMessageUpdate',
      'discussionMessageDelete',
      'suggestionCreate',
      'suggestionUpdate',
      'suggestionReply',
      'suggestionAccept',
      'suggestionRevert',
      'suggestionReject',
      'suggestionDelete',
      'historyRestore',
      'externalConflictResolve',
      'personalFileMaterialize',
      'personalConflictResolve',
      'personalFileSelectionSet',
    ]);
    if (gitMutations.has(message.type)) {
      const control = message.type.replace(/[A-Z]/gu, (letter) => `-${letter.toLowerCase()}`);
      if (!documentControlAllowed(this.identity, state.binding.relativePath, control)) {
        rejectDiscussionRequest(client, absolutePath, message, 'Недостаточно прав для изменения обсуждения.');
        if (message.type === 'reservationUpdate')
          client.send({
            type: 'reservationUpdateResult',
            path: absolutePath,
            id: message.id,
            requestId: message.requestId,
            status: 'error',
            message: 'Недостаточно прав для изменения брони в этом документе.',
          });
        client.send({
          type: 'notice',
          path: absolutePath,
          message:
            'Контрибьюторы мода могут изменять только английские файлы и обсуждать любые документы. Для решений по правкам нужна переводческая роль.',
        });
        return;
      }
    }
    // Heartbeats and cursor motion must not cancel an otherwise safe update.
    if (gitMutations.has(message.type)) this.repositoryEditEpoch += 1;
    const resolvingCanonical =
      message.type === 'externalConflictResolve' && state.binding.gitState?.status === 'conflict';
    const resolvingDisk =
      message.type === 'externalConflictResolve' && state.binding.gitWritable && state.pendingExternal;
    // Resolving a personal Git conflict can be required before the first disk comparison.
    const unblockingInitialReconciliation =
      !state.initialReconciled &&
      state.binding.synced &&
      state.binding.gitWritable &&
      state.binding.personalReady &&
      ((message.type === 'personalConflictResolve' &&
        state.binding.personalGitConflicts?.some(
          (conflict) => conflict.key === message.key && conflict.id === message.conflictId,
        )) ||
        (message.type === 'personalFileMaterialize' && message.mode === 'git' && state.binding.personalSelectionStale));
    if (
      gitMutations.has(message.type) &&
      !resolvingCanonical &&
      !resolvingDisk &&
      !unblockingInitialReconciliation &&
      (!state.binding.synced || !state.binding.gitWritable || (client.kind === 'review' && !state.readySent))
    ) {
      rejectDiscussionRequest(client, absolutePath, message, 'Документ недоступен для изменений. Черновик сохранён.');
      if (message.type === 'reservationUpdate')
        client.send({
          type: 'reservationUpdateResult',
          path: absolutePath,
          id: message.id,
          requestId: message.requestId,
          status: 'error',
          message: 'Документ доступен только для чтения. Обновите Git-версию файла.',
        });
      client.send({
        type: 'notice',
        message: 'Документ недоступен для изменений. Черновик сохранён.',
      });
      return;
    }
    const reviewContentMutations = new Set([
      'edit',
      'snapshot',
      'reviewUpdate',
      'undo',
      'redo',
      'suggestionAccept',
      'suggestionRevert',
      'historyRestore',
    ]);
    if (
      client.kind === 'review' &&
      reviewContentMutations.has(message.type) &&
      state.binding.personalMaterialisationMode !== 'mine'
    ) {
      state.binding.setPersonalMaterialisation('mine', absolutePath);
    }
    if (message.type === 'activate') {
      state.binding.cursor(client, absolutePath, message);
    } else if (message.type === 'deactivate') {
      if (client.activeDocumentPath === absolutePath) {
        state.binding.deactivatePresence(client);
        client.activeDocumentPath = null;
      }
    } else if (message.type === 'close') {
      if (client.activeDocumentPath === absolutePath) {
        state.binding.deactivatePresence(client);
        client.activeDocumentPath = null;
      }
      const binding = state.binding;
      binding.detachPath(client, absolutePath);
      if (binding.clients.size === 0) {
        this.documents.delete(binding.documentId);
        binding.close().catch(() => console.error('[agent] document close failed'));
      }
    } else if (message.type === 'edit') state.binding.edit(client, absolutePath, message);
    else if (message.type === 'snapshot') state.binding.snapshot(client, absolutePath, message);
    else if (message.type === 'reviewUpdate') state.binding.reviewUpdate(client, absolutePath, message);
    else if (message.type === 'cursor') {
      if (client.activeDocumentPath !== absolutePath) {
        throw new Error('Cursor update does not belong to the active document');
      }
      state.binding.cursor(client, absolutePath, message);
    } else if (message.type === 'undo') state.binding.undo(client);
    else if (message.type === 'redo') state.binding.redo(client);
    else if (message.type === 'reservationCreate') state.binding.createReservation(client, absolutePath, message);
    else if (message.type === 'reservationUpdate') state.binding.updateReservation(client, absolutePath, message);
    else if (message.type === 'reservationDeleteAt') state.binding.deleteReservationAt(client, absolutePath, message);
    else if (message.type === 'reservationDelete') state.binding.deleteReservation(client, absolutePath, message);
    else if (message.type === 'commentCreate') state.binding.createComment(client, absolutePath, message);
    else if (['discussionMessageUpdate', 'discussionMessageDelete'].includes(message.type))
      mutateDiscussion(state.binding, client, absolutePath, message);
    else if (message.type === 'commentReply') state.binding.replyToDiscussion(client, absolutePath, message, 'comment');
    else if (message.type === 'commentStatus') state.binding.setCommentStatus(client, absolutePath, message);
    else if (message.type === 'commentDelete') state.binding.deleteReviewItem(client, absolutePath, message, 'comment');
    else if (message.type === 'suggestionCreate') state.binding.createSuggestion(client, absolutePath, message);
    else if (message.type === 'suggestionUpdate') state.binding.updateSuggestion(client, absolutePath, message);
    else if (message.type === 'suggestionReply')
      state.binding.replyToDiscussion(client, absolutePath, message, 'suggestion');
    else if (message.type === 'suggestionAccept')
      state.binding.decideSuggestion(client, absolutePath, message, 'accept');
    else if (message.type === 'suggestionRevert')
      state.binding.decideSuggestion(client, absolutePath, message, 'revert');
    else if (message.type === 'suggestionReject')
      state.binding.decideSuggestion(client, absolutePath, message, 'reject');
    else if (message.type === 'suggestionDelete')
      state.binding.deleteReviewItem(client, absolutePath, message, 'suggestion');
    else if (message.type === 'historyRequest') {
      this.requestHistoryVersion(client, absolutePath, state.binding, message.id).catch(() => {
        state.binding.socket?.send(JSON.stringify({ type: 'history-get', id: message.id }));
      });
    } else if (message.type === 'historyRestore')
      state.binding.socket?.send(
        JSON.stringify({
          type: 'history-restore',
          id: message.id,
          headId: message.headId,
          author: this.options.user,
          color: this.options.color,
        }),
      );
    else if (message.type === 'personalFileMaterialize') {
      state.binding.setPersonalMaterialisation(String(message.mode), absolutePath);
    } else if (message.type === 'personalFileSelectionSet') {
      if (
        !state.binding.setPersonalSelection(
          absolutePath,
          String(message.changeId),
          message.include === 1,
          String(message.revision),
        )
      ) {
        client.send({
          type: 'notice',
          path: absolutePath,
          message: 'Не удалось изменить состав локального файла: состояние документа уже изменилось.',
        });
      }
    } else if (message.type === 'personalConflictResolve') {
      state.binding.personalReady = false;
      state.binding.socket?.send(
        JSON.stringify({
          type: 'personal-projection-resolve',
          key: message.key,
          choice: message.choice,
          conflictId: message.conflictId,
          author: this.options.user,
          color: this.options.color,
        }),
      );
      state.binding.requestPersonalDocument();
    } else if (message.type === 'documentVariantRequest') {
      state.binding.requestDocumentVariant(
        client,
        absolutePath,
        String(message.authorId),
        String(message.variantEpoch ?? ''),
      );
    } else if (message.type === 'documentVariantsRequest') {
      state.variantMineText = undefined;
      state.variantGitText = undefined;
      state.variantSharedSent = false;
      state.variantMineRevision = '';
      state.binding.emitDocumentVariants(client);
    } else if (message.type === 'avatarSet' || message.type === 'avatarDelete') {
      this.updateAvatar(client, message.type === 'avatarSet' ? message.avatarBase64 : '').catch(() => {
        client.send({ type: 'error', message: 'Не удалось обновить аватар.' });
      });
    } else if (message.type === 'externalConflictResolve')
      state.binding.resolveExternalConflict(client, absolutePath, message);
    else throw new Error(`Unknown Review message type: ${message.type}`);
  }

  historyCacheKey(binding, id) {
    return JSON.stringify([this.options.server, binding.documentId, String(id)]);
  }

  rememberHistoryVersion(binding, message) {
    const value = { id: String(message.id), textBase64: String(message.textBase64) };
    this.diffCache.set('document-history', this.historyCacheKey(binding, message.id), value).catch(() => {});
  }

  async requestHistoryVersion(client, absolutePath, binding, id) {
    const cached = await this.diffCache.get('document-history', this.historyCacheKey(binding, id));
    const state = client.documents.get(absolutePath);
    if (!state || state.binding !== binding) return;
    if (cached?.id === String(id) && typeof cached.textBase64 === 'string') {
      client.send({ type: 'historyVersion', path: absolutePath, ...cached });
      return;
    }
    binding.socket?.send(JSON.stringify({ type: 'history-get', id }));
  }

  async updateAvatar(client, avatarBase64) {
    const payload = await this.authRequest('/api/auth/avatar', {
      method: avatarBase64 ? 'PUT' : 'DELETE',
      body: avatarBase64 ? JSON.stringify({ avatarBase64 }) : undefined,
    });
    this.updateIdentity(payload.user);
    client.send({ type: 'notice', message: avatarBase64 ? 'Аватар обновлён.' : 'Аватар удалён.' });
  }

  async authRequest(route, options = {}) {
    const token = this.options.token;
    const revision = this.sessionRevision;
    try {
      const result = await requestAgentJson(this.options, route, options, this.requestController?.signal);
      if (revision !== this.sessionRevision) throw new Error(REVIEW_LOGIN_REQUIRED);
      return result;
    } catch (error) {
      if (
        revision === this.sessionRevision &&
        ([
          'token_required',
          'invalid_session',
          'expired_session',
          'account_disabled',
          'temporary_password_change_required',
        ].includes(error.code) ||
          (route === '/api/auth/me' && [401, 403].includes(error.status)))
      )
        this.rejectSession(token);
      throw error;
    }
  }

  rejectSession(token) {
    if (token !== this.options.token || this.reviewAccess === 'denied') return;
    this.sessionRevision += 1;
    this.reviewAccess = 'denied';
    this.identity = null;
    this.directory = [];
    clearTimeout(this.sessionExpiryTimer);
    this.sessionExpiryTimer = null;
    const watcher = this.sessionSocket;
    this.sessionSocket = null;
    watcher?.terminate();
    this.onReviewAccessLost?.();
  }

  async reloadReviewCredential() {
    if (this.closing || !this.options.readToken) return this.refreshAccountStatus();
    this.credentialReloadPromise ??= (async () => {
      this.lastCredentialReadAt = performance.now();
      const token = await this.options.readToken(this.options.server);
      if (this.closing) return;
      if (token !== this.options.token) {
        this.rejectSession(this.options.token);
        this.options.token = token;
        this.reviewAccess = token ? 'unknown' : 'denied';
        this.sessionRevision += 1;
        await this.accountRefreshPromise?.catch(() => {});
      }
      await this.refreshAccountStatus();
    })().finally(() => {
      this.credentialReloadPromise = null;
    });
    return this.credentialReloadPromise;
  }

  async requireReviewAccess() {
    try {
      await this.reloadReviewCredential();
    } catch {
      // Transport failures leave the current access decision in effect.
    }
    if (this.reviewAccess === 'denied') throw new Error(REVIEW_LOGIN_REQUIRED);
  }

  scheduleSessionExpiry(sessionRemainingMs) {
    clearTimeout(this.sessionExpiryTimer);
    this.sessionExpiryTimer = null;
    if (!Number.isFinite(sessionRemainingMs)) return;
    const expiry = performance.now() + sessionRemainingMs;
    const token = this.options.token;
    const schedule = () => {
      const remaining = expiry - performance.now();
      if (remaining <= 0) {
        this.rejectSession(token);
        return;
      }
      this.sessionExpiryTimer = setTimeout(schedule, Math.min(remaining, 2_147_483_647));
      this.sessionExpiryTimer.unref();
    };
    schedule();
  }

  refreshAccountStatus() {
    if (this.closing) return Promise.resolve();
    const revision = this.sessionRevision;
    this.accountRefreshPromise ??= (async () => {
      const health = this.authRequest('/health', { method: 'GET' })
        .then((payload) => {
          this.serverVersion = String(payload.version ?? '');
          this.serverSupportsCli = payload.cliAutomation === true;
        })
        .catch(() => {});
      try {
        const payload = await this.authRequest('/api/auth/me', { method: 'GET' });
        if (this.closing || revision !== this.sessionRevision || !payload.user) return;
        if (payload.user.temporaryPassword) {
          this.rejectSession(this.options.token);
          return;
        }
        this.reviewAccess = 'allowed';
        this.updateIdentity(payload.user);
        this.scheduleSessionExpiry(payload.sessionRemainingMs);
        if (this.onReviewAccessLost && this.reviewAccess === 'allowed') watchAgentSession(this);
      } finally {
        await health;
      }
    })().finally(() => {
      this.accountRefreshPromise = null;
    });
    return this.accountRefreshPromise;
  }

  async ensureCliServerSupport(signal) {
    if (this.serverSupportsCli === true) return true;
    const payload = await this.authRequest('/health', { method: 'GET', signal });
    this.serverVersion = String(payload.version ?? '');
    this.serverSupportsCli = payload.cliAutomation === true;
    return this.serverSupportsCli;
  }

  async issueRecoveryCode(client) {
    const payload = await this.authRequest('/api/auth/recovery/issue', { method: 'POST', body: '{}' });
    this.updateIdentity(payload.user);
    client.send({ type: 'recoveryCode', recoveryCode: payload.code });
  }

  async confirmRecoveryCode(client, recoveryCode) {
    const payload = await this.authRequest('/api/auth/recovery/confirm', {
      method: 'POST',
      body: JSON.stringify({ recoveryCode }),
    });
    this.updateIdentity(payload.user);
    client.send({ type: 'notice', message: 'Код восстановления сохранён и активирован.' });
  }

  async discardRecoveryCode(client) {
    const payload = await this.authRequest('/api/auth/recovery/discard', { method: 'POST', body: '{}' });
    this.updateIdentity(payload.user);
    client.send({ type: 'notice', message: 'Несохранённый код аннулирован. Можно выпустить новый.' });
  }

  attachAuthenticatedClient(client) {
    const connections = new Set([...this.clients].map((item) => item.connectionId ?? item.clientId));
    if (!client?.authenticated || (connections.size >= 8 && !connections.has(client.connectionId ?? client.clientId)))
      return false;
    this.clients.add(client);
    this.clientsById.set(client.clientId, client);
    this.sendAgentHello(client);
    console.log('[agent] local review client connected');
    return true;
  }

  detachClient(client) {
    this.repositoryEditEpoch += 1;
    this.clients.delete(client);
    this.clientsById.delete(client.clientId);
    const bindings = new Set([...client.documents.values()].map((state) => state.binding));
    for (const binding of bindings) binding.detach(client);
    client.documents.clear();
    client.workspaceUnavailableDocuments?.clear();
    client.ignoredDocuments?.clear();
    client.activeDocumentPath = null;
    for (const binding of bindings) {
      if (binding.clients.size !== 0) continue;
      this.documents.delete(binding.documentId);
      binding.close().catch(() => console.error('[agent] document close failed'));
    }
    console.log('[agent] local review client disconnected');
  }

  async close() {
    this.closing = true;
    this.requestController?.abort();
    this.sessionSocket?.terminate();
    clearTimeout(this.sessionExpiryTimer);
    clearInterval(this.accountRefreshTimer);
    clearInterval(this.gitCommitTimer);
    if (this.branchDebounce) clearTimeout(this.branchDebounce);
    this.branchWatcher?.close();
    for (const client of this.clients) client.websocket?.close();
    await Promise.all([...this.documents.values()].map((binding) => binding.close()));
  }
}
