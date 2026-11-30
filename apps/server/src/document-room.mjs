import crypto from 'node:crypto';
import fs from 'node:fs/promises';
import {
  canEditDocument,
  requireDocumentEdit,
  requireDocumentControl,
} from '../../../packages/shared/src/document-permissions.mts';
import { currentDocumentActor } from './document-actor.mjs';
import path from 'node:path';
import { WebSocket } from 'ws';
import * as Y from 'yjs';
import { CrdtUpdateValidator, CrdtValidationError } from './crdt-validator.mjs';
import { DocumentHistory } from './document-history.mjs';
import { planDocumentReplacement } from './document-replacement.mjs';
import { evaluateDiskMerge } from './disk-merge.mjs';
import { mergeConflictId, mergeStateRevision } from '../../../packages/shared/src/merge-state.mts';
import { encodeMergeText, decodeMergeText } from '../../../packages/shared/src/merge-wire.mts';

function truncateConflictText(value) {
  const bytes = Buffer.from(String(value ?? ''), 'utf8');
  return bytes.length <= 60 * 1024
    ? bytes.toString('utf8')
    : `${bytes.subarray(0, 60 * 1024).toString('utf8')}\n… diff truncated …`;
}
import {
  ProtocolLimitError,
  byteLength,
  controlledString,
  controlledText,
  sendDocumentSnapshot,
  sendWithBackpressure,
} from './protocol-limits.mts';
import {
  MAX_DELETED_OBJECT_IDS,
  minimalCommentThread,
  minimalDeletedIds,
  minimalDeletedObjects,
  minimalDiscussionMessage,
  minimalReservation,
  minimalSuggestion,
  parseRoomMetadata,
  publicDiscussionItems,
} from './room-metadata.mjs';
import { expiredPresenceIds } from '../../../packages/shared/src/presence.mts';
import { mergeLocalisationThreeWay } from '../../../packages/shared/src/merge.mts';
import { computeSingleReplace, keysInsideRange } from '../../../packages/shared/src/text.mts';
import { textChangeSummary } from './notification-summary.mjs';
import { auditDocumentControl, auditDocumentEdit } from './document-audit.mjs';
import { applyDiscussionControl, isDiscussionWrite, receiveDiscussionWrite } from './discussion-control.mjs';
import {
  editableSuggestionDraft,
  newDiscussionMessage,
  newSuggestion,
  withRoomForMessages,
} from './document-review-policy.mjs';
import { projectedSuggestionStateBytes } from './document-suggestion-projection.mjs';
import { repairReservationAnchors } from './reservation-anchors.mjs';
import { updateReservation } from './reservation-update.mjs';
import {
  captureReviewAnchor,
  captureReviewAnchors,
  repairReviewAnchors,
  resolveReviewRange,
} from './review-anchors.mjs';
import {
  DISPLAY_VERSION,
  MAX_CLIENTS_PER_ROOM,
  MAX_CRDT_UPDATE_BYTES,
  MAX_MESSAGE_BYTES,
  MAX_PRESENCES_PER_CONNECTION,
  MAX_ROOM_STATE_BYTES,
  PRESENCE_SWEEP_MILLISECONDS,
  PRESENCE_TTL_MILLISECONDS,
  PROTOCOL_VERSION,
  PROTOCOL_NAME,
  PROTOCOL_ABBREVIATION,
} from '../../../packages/shared/src/constants.mts';

const MAX_ROOM_METADATA_BYTES = 2 * 1024 * 1024;
const PERSIST_DEBOUNCE_MILLISECONDS = 200;
const PERSIST_DEADLINE_MILLISECONDS = 2_000;
const PERSIST_RETRY_MILLISECONDS = 2_000;
const MAX_RESERVATIONS_PER_ROOM = 500;
const MAX_COMMENT_THREADS_PER_ROOM = 500;
const MAX_SUGGESTIONS_PER_ROOM = 500;
const crdtValidator = new CrdtUpdateValidator({ maximumStateBytes: MAX_ROOM_STATE_BYTES });

export async function closeDocumentRoomValidator() {
  await crdtValidator.close();
}

export class DocumentRoom {
  static async load(
    dataDirectory,
    documentId,
    authStore,
    registry,
    canonicalSource = null,
    canonicalSnapshot = null,
    readOnly = false,
    skipCanonical = false,
  ) {
    const hash = crypto.createHash('sha256').update(documentId).digest('hex');
    const room = new DocumentRoom(dataDirectory, documentId, hash, authStore, registry, canonicalSource, readOnly);
    try {
      await room.loadFromDisk();
    } catch (error) {
      room.destroy();
      throw error;
    }
    if (!readOnly && !skipCanonical && canonicalSource?.enabled) {
      try {
        await room.applyCanonicalSnapshot(canonicalSnapshot ?? (await canonicalSource.snapshot(documentId)));
      } catch (error) {
        if (!room.gitBase || !room.hasStoredState) {
          room.destroy();
          throw error;
        }
        room.gitBase.stale = true;
        room.schedulePersist();
        console.warn(`[server] using persisted read-only Git base for ${documentId}`);
      }
    }
    return room;
  }

  constructor(dataDirectory, documentId, hash, authStore, registry, canonicalSource = null, readOnly = false) {
    this.documentId = documentId;
    this.readOnly = readOnly;
    this.hash = hash;
    this.document = new Y.Doc();
    this.clients = new Set();
    this.seedClaimed = false;
    this.hasStoredState = false;
    this.reservations = [];
    this.commentThreads = [];
    this.suggestions = [];
    this.deletedCommentIds = [];
    this.deletedSuggestionIds = [];
    this.deletedReservationIds = [];
    this.gitBase = null;
    this.gitConflict = false;
    this.gitConflicts = [];
    this.pendingGitSnapshot = null;
    this.gitConflictResolutions = {};
    this.canonicalSource = canonicalSource;
    this.presences = new Map();
    this.presenceLastSeen = new Map();
    this.presenceOwners = new Map();
    this.personalProjectionCache = new WeakMap();
    this.updatePath = path.join(dataDirectory, 'documents', `${hash}.update`);
    this.metadataPath = path.join(dataDirectory, 'documents', `${hash}.json`);
    this.historyPath = path.join(dataDirectory, 'documents', `${hash}.history.json`);
    this.history = new DocumentHistory(this.historyPath);
    this.persistTimer = null;
    this.persistDeadlineTimer = null;
    this.persistRetryTimer = null;
    this.queuedPersist = null;
    this.persistPromise = Promise.resolve();
    this.messageQueue = Promise.resolve();
    this.authStore = authStore;
    this.registry = registry;
    this.stateBudgetBytes = 0;
    this.revision = 0;
    this.persistedBytes = registry.persistedBytesFor(hash);
    this.lastAccessAt = Date.now();
    this.destroyed = false;
    this.presenceTimer = setInterval(() => this.expirePresences(), PRESENCE_SWEEP_MILLISECONDS);
    this.presenceTimer.unref();

    this.document.on('update', (update, origin) => {
      if (origin === 'disk') return;
      this.hasStoredState = true;
      this.revision += 1;
      const source = origin?.socket ?? origin;
      const account =
        origin?.actor ??
        (!this.authStore.required
          ? (source?.localActor ?? null)
          : source?.identity
            ? (this.authStore.findDirectoryUser(source.identity, source.identity.id) ?? source.identity)
            : null);
      const currentText = this.document.getText('content').toString();
      const previousText = this.eventText ?? currentText;
      this.eventText = currentText;
      if (this.documentId.startsWith('ticket-') && account?.id && previousText !== currentText) {
        const ticketId = this.documentId.slice('ticket-'.length, this.documentId.indexOf(':'));
        try {
          const ticket = this.registry.ticketStore?.mutable(ticketId);
          this.registry.eventJournal?.append('ticket-edited', account, [ticket?.creatorId], {
            ticketId,
            ticketTitle: ticket?.title ?? '',
            documentId: this.documentId,
            ...textChangeSummary(previousText, currentText),
          });
        } catch {
          /* ticket may have been removed concurrently */
        }
      }
      const historyChanged = this.history.record(currentText, account, origin?.historyReason ?? 'edit', {
        suggestion: origin?.suggestion,
      });
      this.schedulePersist();
      for (const client of this.clients) {
        if (client !== origin && client.readyState === WebSocket.OPEN) {
          sendWithBackpressure(client, update, { binary: true });
        }
      }
      if (historyChanged) this.broadcastHistory();
    });
  }

  async loadFromDisk() {
    try {
      const stats = await fs.stat(this.updatePath);
      if (stats.size > MAX_ROOM_STATE_BYTES) {
        throw new ProtocolLimitError('Persisted document exceeds the room state limit');
      }
      const update = await fs.readFile(this.updatePath);
      Y.applyUpdate(this.document, update, 'disk');
      this.hasStoredState = true;
      const encoded = Y.encodeStateAsUpdate(this.document);
      if (encoded.byteLength > MAX_ROOM_STATE_BYTES) {
        throw new ProtocolLimitError('Persisted document exceeds the room state limit');
      }
      this.stateBudgetBytes = encoded.byteLength;
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
    await this.history.load({ readOnly: this.readOnly });
    this.eventText = this.document.getText('content').toString();
    if (!this.readOnly) this.history.ensureBaseline(this.eventText);
    try {
      const stats = await fs.stat(this.metadataPath);
      if (stats.size > MAX_ROOM_METADATA_BYTES) {
        throw new ProtocolLimitError('Persisted room metadata exceeds the server limit');
      }
      const metadata = parseRoomMetadata(await fs.readFile(this.metadataPath, 'utf8'));
      this.reservations = (Array.isArray(metadata.reservations) ? metadata.reservations : [])
        .filter((reservation) => !reservation.deletedAt)
        .slice(0, MAX_RESERVATIONS_PER_ROOM)
        .map(minimalReservation);
      this.commentThreads = (Array.isArray(metadata.commentThreads) ? metadata.commentThreads : [])
        .slice(0, MAX_COMMENT_THREADS_PER_ROOM)
        .map(minimalCommentThread);
      this.suggestions = (Array.isArray(metadata.suggestions) ? metadata.suggestions : [])
        .slice(0, MAX_SUGGESTIONS_PER_ROOM)
        .map(minimalSuggestion);
      this.deletedCommentIds = minimalDeletedIds(metadata.deletedCommentIds);
      this.deletedSuggestionIds = minimalDeletedIds(metadata.deletedSuggestionIds);
      this.deletedReservationIds = minimalDeletedIds(metadata.deletedReservationIds);
      if (this.history.reconcileSuggestionAttribution(this.suggestions)) this.schedulePersist();
      if (metadata.gitBase && typeof metadata.gitBase === 'object') {
        this.gitBase = {
          branch: String(metadata.gitBase.branch ?? ''),
          commit: String(metadata.gitBase.commit ?? ''),
          blob: String(metadata.gitBase.blob ?? ''),
          checkedAt: Number(metadata.gitBase.checkedAt ?? 0),
          changedFiles: Array.isArray(metadata.gitBase.changedFiles)
            ? metadata.gitBase.changedFiles.map(String).slice(0, 5000)
            : [],
          text: String(metadata.gitBase.text ?? ''),
          stale: metadata.gitBase.stale === true,
          deleted: metadata.gitBase.deleted === true,
        };
      }
      if (repairReservationAnchors(this.document, this.reservations)) this.schedulePersist();
      const reviewItems = [...this.commentThreads, ...this.suggestions];
      let reviewMetadataChanged = false;
      for (const item of reviewItems) {
        const resolved = resolveReviewRange(this.document, item);
        if (!item.anchorLocator && resolved?.start === 0 && resolved.end === 0) {
          item.orphaned = true;
          reviewMetadataChanged = true;
        } else if (!item.anchorLocator && captureReviewAnchor(this.document, item)) {
          reviewMetadataChanged = true;
        }
      }
      if (repairReviewAnchors(this.document, reviewItems)) reviewMetadataChanged = true;
      if (reviewMetadataChanged) this.schedulePersist();
    } catch (error) {
      if (error instanceof SyntaxError || error instanceof TypeError) {
        throw new ProtocolLimitError('Persisted room metadata is corrupt', 1011);
      }
      if (error.code !== 'ENOENT') throw error;
    }
  }

  addClient(socket) {
    if (this.destroyed) throw new ProtocolLimitError('The document room has closed', 1013);
    if (this.registry.isUnavailableBranch(this.documentId)) {
      const branch = this.documentId.split(':', 1)[0];
      throw new ProtocolLimitError(
        'Branch merge is in progress or complete',
        this.registry.mergedBranches.has(branch) ? 4002 : 1013,
      );
    }
    if (this.clients.size >= MAX_CLIENTS_PER_ROOM) {
      throw new ProtocolLimitError('This document already has too many connected clients', 1013);
    }
    this.expirePresences();
    this.clients.add(socket);
    socket.presenceIds = new Set();
    this.lastAccessAt = Date.now();
    const content = this.document.getText('content');
    socket.gitWritable =
      !socket.gitChecking &&
      (!this.gitBase ||
        (!this.gitBase.stale &&
          !this.gitConflict &&
          Boolean(socket.localBlob && socket.localBlob === this.gitBase.blob)));
    const canSeed =
      !socket.automation &&
      !socket.gitChecking &&
      canEditDocument(currentDocumentActor(this.authStore, socket.identity), this.documentId) &&
      !this.gitBase &&
      content.length === 0 &&
      !this.seedClaimed;
    if (canSeed) this.seedClaimed = true;
    sendDocumentSnapshot(
      socket,
      Y.encodeStateAsUpdate(this.document),
      JSON.stringify({
        type: 'synced',
        protocol: PROTOCOL_VERSION,
        protocolName: PROTOCOL_NAME,
        protocolAbbreviation: PROTOCOL_ABBREVIATION,
        version: DISPLAY_VERSION,
        documentId: this.documentId,
        canSeed,
        git: this.gitBase
          ? socket.gitChecking
            ? {
                status: 'checking',
                branch: this.gitBase.branch,
                remoteHead: this.gitBase.commit,
                checkedAt: this.gitBase.checkedAt,
              }
            : this.gitConflict && !this.gitBase.stale && this.pendingGitSnapshot
              ? this.gitConflictStatusFor(socket)
              : { ...this.gitStatusFor(socket), checkedAt: this.gitBase.checkedAt }
          : null,
        reservations: this.activeReservations(),
        reservationUpdates: true,
        discussionUpdates: true,
        ...(socket.automation
          ? {
              automationReadOnly: !socket.automationWrites,
              automationWrites: socket.automationWrites === true,
              initialised: this.hasStoredState,
            }
          : {}),
        commentThreads: publicDiscussionItems(this.commentThreads),
        suggestions: publicDiscussionItems(this.suggestions),
        history: this.history.summaries(),
        historyHeadId: this.history.headId(),
        presences: [...this.presences.values()],
        identity: socket.identity
          ? {
              id: socket.identity.id,
              displayName: socket.identity.displayName,
              roles: socket.identity.roles,
              avatarBase64: socket.identity.avatarBase64 ?? '',
            }
          : null,
        directory: this.authStore.directory(socket.identity),
      }),
    );
  }

  clientWritable(socket) {
    return !socket.gitChecking && socket.gitWritable !== false && !this.gitConflict;
  }

  gitStatusFor(client, snapshot = this.gitBase) {
    if (snapshot.stale)
      return {
        type: 'git-status',
        status: snapshot.deleted ? 'branch-deleted' : 'git-unavailable',
        branch: snapshot.branch,
        localHead: client.localHead ?? '',
        remoteHead: snapshot.commit,
        reason: snapshot.deleted ? 'remote-branch-deleted' : 'canonical-git-unavailable',
        message: snapshot.deleted
          ? 'The branch was deleted without a verified merge; server data and tickets are preserved'
          : 'Canonical Git is unavailable; editing is paused until it recovers',
      };
    const writable = Boolean(client.localBlob && client.localBlob === snapshot.blob);
    const changedFiles = [...new Set([...(client.changedFiles ?? []), ...(snapshot.changedFiles ?? [])])].slice(0, 500);
    client.changedFiles = changedFiles;
    return {
      type: 'git-status',
      status: writable ? (client.localHead === snapshot.commit ? 'current' : 'branch-outdated') : 'file-outdated',
      branch: snapshot.branch,
      localHead: client.localHead ?? '',
      remoteHead: snapshot.commit,
      localBlob: client.localBlob ?? '',
      remoteBlob: snapshot.blob,
      changedFiles,
      reason: !client.localBlob ? 'local-file-not-in-head' : writable ? 'branch-head-outdated' : 'file-blob-differs',
      message: writable ? 'A newer canonical branch commit is available' : 'A newer canonical commit changed this file',
    };
  }

  canonicalConflictRevision(snapshot = this.pendingGitSnapshot) {
    return mergeStateRevision(
      this.gitBase?.text ?? '',
      this.document.getText('content').toString(),
      snapshot?.text ?? '',
    );
  }

  serialiseGitConflicts(conflicts = this.gitConflicts, snapshot = this.pendingGitSnapshot) {
    const revision = this.canonicalConflictRevision(snapshot);
    return conflicts.slice(0, 1000).map((item) => ({
      key: item.key,
      label: item.label,
      conflictId: mergeConflictId(revision, item.key),
      baseLine: truncateConflictText(item.baseLine),
      collaborativeLine: truncateConflictText(item.collaborativeLine),
      externalLine: truncateConflictText(item.externalLine),
      detail:
        item.key === '__file_structure__'
          ? 'Комментарии или структура файла изменены с обеих сторон.'
          : item.key === '__duplicate_keys__'
            ? 'В файле есть повторяющиеся ключи; выбор применяется ко всему файлу.'
            : 'Один и тот же ключ изменён в Git и в совместном документе.',
    }));
  }

  gitConflictStatusFor(client, snapshot = this.pendingGitSnapshot) {
    return {
      type: 'git-status',
      status: 'conflict',
      branch: snapshot.branch,
      localHead: client.localHead ?? '',
      remoteHead: snapshot.commit,
      localBlob: client.localBlob ?? '',
      remoteBlob: snapshot.blob,
      changedFiles: (snapshot.changedFiles ?? []).slice(0, 500),
      reason: 'merge-conflict',
      checkedAt: snapshot.checkedAt,
      conflicts: this.serialiseGitConflicts(this.gitConflicts, snapshot),
      message: 'Canonical Git update conflicts with live edits',
    };
  }

  broadcastGitConflict(snapshot, conflicts, { gitChecked = true } = {}) {
    this.gitConflictRevision = this.canonicalConflictRevision(snapshot);
    this.gitConflicts = conflicts;
    for (const client of this.clients) {
      if (client.gitChecking && !gitChecked) continue;
      client.gitChecking = false;
      client.gitWritable = false;
      if (client.readyState === WebSocket.OPEN) {
        sendWithBackpressure(client, JSON.stringify(this.gitConflictStatusFor(client, snapshot)));
      }
    }
  }

  finishCanonicalSnapshot(snapshot, merged, { gitChecked = true } = {}) {
    const replacement = merged.changed ? this.prepareReplacement(merged.text) : null;
    if (replacement) this.registry.assertStateBudget(this, replacement.stateBytes);
    this.history.updateGitBase(snapshot.text);
    this.clearCanonicalConflict();
    this.gitBase = { ...snapshot };
    if (replacement) this.replacePrepared(replacement, null, 'git-refresh');
    else {
      this.schedulePersist();
      this.broadcastHistory();
    }
    this.broadcastCanonicalStatus(snapshot, { gitChecked });
  }

  clearCanonicalConflict() {
    this.gitConflict = false;
    this.gitConflicts = [];
    this.gitConflictRevision = '';
    this.pendingGitSnapshot = null;
    this.gitConflictResolutions = {};
  }

  sendCanonicalStatus(client, snapshot) {
    client.gitChecking = false;
    const status =
      this.gitConflict && !snapshot.stale && this.pendingGitSnapshot
        ? this.gitConflictStatusFor(client)
        : this.gitStatusFor(client, snapshot);
    client.gitWritable = ['current', 'branch-outdated'].includes(status.status);
    if (client.readyState === WebSocket.OPEN) sendWithBackpressure(client, JSON.stringify(status));
  }

  broadcastCanonicalStatus(snapshot, { gitChecked = true } = {}) {
    for (const client of this.clients) {
      if (client.gitChecking && !gitChecked) continue;
      this.sendCanonicalStatus(client, snapshot);
    }
  }

  async applyCanonicalSnapshot(snapshot) {
    if (!snapshot) return;
    if (snapshot.stale) {
      this.gitBase = { ...(this.gitBase ?? snapshot), stale: true, deleted: snapshot.deleted === true };
      this.broadcastCanonicalStatus(this.gitBase);
      this.schedulePersist();
      return;
    }
    const current = this.document.getText('content').toString();
    if (!this.gitBase) {
      this.history.updateGitBase(snapshot.text);
      this.gitBase = { ...snapshot };
      if (!current && snapshot.text) this.replaceText(snapshot.text, null, 'git-base');
      this.schedulePersist();
      return;
    }
    if (this.gitBase.commit === snapshot.commit && this.gitBase.blob === snapshot.blob) {
      this.gitBase.checkedAt = snapshot.checkedAt;
      this.gitBase.stale = false;
      this.gitBase.deleted = false;
      this.clearCanonicalConflict();
      this.broadcastCanonicalStatus(this.gitBase);
      return;
    }
    const continuingConflict =
      this.pendingGitSnapshot?.blob === snapshot.blob &&
      this.gitConflictRevision === this.canonicalConflictRevision(snapshot);
    const merged = mergeLocalisationThreeWay(
      this.gitBase.text,
      current,
      snapshot.text,
      continuingConflict ? this.gitConflictResolutions : {},
    );
    if (merged.conflicts.length > 0) {
      this.gitBase.stale = false;
      this.gitBase.deleted = false;
      this.gitConflict = true;
      this.gitConflicts = merged.conflicts;
      if (!continuingConflict) this.gitConflictResolutions = {};
      this.pendingGitSnapshot = { ...snapshot };
      this.broadcastGitConflict(snapshot, merged.conflicts);
      return;
    }
    this.finishCanonicalSnapshot(snapshot, merged);
  }

  async refreshCanonical() {
    if (!this.canonicalSource?.enabled || this.clients.size === 0) return;
    this.canonicalRefresh ??= (async () => {
      try {
        const snapshot = await this.canonicalSource.snapshot(this.documentId, { force: true });
        await this.enqueueMessage(() => !this.destroyed && this.applyCanonicalSnapshot(snapshot));
        return snapshot;
      } catch (error) {
        await this.enqueueMessage(() => {
          if (!this.destroyed && this.gitBase) return this.applyCanonicalSnapshot({ ...this.gitBase, stale: true });
        });
        throw error;
      }
    })().finally(() => {
      this.canonicalRefresh = null;
    });
    return this.canonicalRefresh;
  }

  broadcastDirectory() {
    for (const client of this.clients) {
      if (client.readyState !== WebSocket.OPEN) continue;
      sendWithBackpressure(
        client,
        JSON.stringify({
          type: 'directory',
          users: this.authStore.directory(client.identity),
        }),
      );
    }
  }

  currentText() {
    this.lastAccessAt = Date.now();
    return this.document.getText('content').toString();
  }

  automationRevision(source = this.currentText()) {
    return crypto.createHash('sha256').update(`${this.documentId}\0${source}`).digest('hex');
  }

  recordDeletedObject(field, id) {
    const list = (this[field] ??= []);
    const index = list.indexOf(id);
    if (index >= 0) list.splice(index, 1);
    list.push(id);
    if (list.length > MAX_DELETED_OBJECT_IDS) list.splice(0, list.length - MAX_DELETED_OBJECT_IDS);
  }

  hasAuthoritativeState() {
    return this.hasStoredState || this.seedClaimed || this.document.getText('content').length > 0;
  }

  prepareReplacement(nextText) {
    const value = controlledText(nextText, 'Document text', MAX_ROOM_STATE_BYTES);
    const previous = this.document.getText('content').toString();
    const delta = planDocumentReplacement(previous, value);
    const revision = this.revision;
    const candidate = new Y.Doc({ gc: this.document.gc });
    try {
      Y.applyUpdate(candidate, Y.encodeStateAsUpdate(this.document));
      // Use the live author's ID only inside this isolated budget simulation.
      candidate.clientID = this.document.clientID;
      const candidateText = candidate.getText('content');
      candidateText.applyDelta(delta);
      if (candidateText.toString() !== value) throw new ProtocolLimitError('Cannot prepare document replacement');
      const stateBytes = Y.encodeStateAsUpdate(candidate).byteLength;
      if (stateBytes > MAX_ROOM_STATE_BYTES) {
        throw new ProtocolLimitError('Document state exceeds the per-room limit');
      }
      return { delta, revision, stateBytes };
    } finally {
      candidate.destroy();
    }
  }

  replacePrepared(prepared, actor, historyReason = 'ticket-operation') {
    if (prepared.revision !== this.revision) throw new ProtocolLimitError('Document changed before replacement');
    if (!prepared.delta.length) return;
    const reviewItems = [...this.commentThreads, ...this.suggestions];
    captureReviewAnchors(this.document, reviewItems);
    this.document.transact(
      () => {
        this.document.getText('content').applyDelta(prepared.delta);
      },
      { actor, historyReason },
    );
    if (this.reservations.length) {
      repairReservationAnchors(this.document, this.reservations, { force: true });
      this.broadcastReservations();
    }
    repairReviewAnchors(this.document, reviewItems, { force: true });
    this.broadcastReview();
    this.stateBudgetBytes = Y.encodeStateAsUpdate(this.document).byteLength;
    this.lastAccessAt = Date.now();
  }

  replaceText(nextText, actor, historyReason = 'ticket-operation') {
    const prepared = this.prepareReplacement(nextText);
    this.registry.assertStateBudget(this, prepared.stateBytes);
    this.replacePrepared(prepared, actor, historyReason);
  }

  removeClient(socket) {
    this.clients.delete(socket);
    this.lastAccessAt = Date.now();
    for (const clientId of socket.presenceIds ?? []) {
      this.presences.delete(clientId);
      this.presenceLastSeen.delete(clientId);
      this.presenceOwners.delete(clientId);
      this.broadcastJson({ type: 'presence-left', clientId });
    }
    socket.presenceIds?.clear();
  }

  expirePresences(now = Date.now()) {
    for (const clientId of expiredPresenceIds(this.presenceLastSeen, now, PRESENCE_TTL_MILLISECONDS)) {
      this.presenceLastSeen.delete(clientId);
      if (this.presences.delete(clientId)) {
        const owner = this.presenceOwners.get(clientId);
        owner?.presenceIds?.delete(clientId);
        this.presenceOwners.delete(clientId);
        this.broadcastJson({ type: 'presence-left', clientId });
      }
    }
  }

  activeReservations() {
    return this.reservations;
  }

  actorFor(socket, message, label) {
    const actor = this.authStore.required
      ? this.authStore.findDirectoryUser(socket.identity, socket.identity?.id)
      : {
          id: `local:${String(socket.identity?.displayName ?? message.author ?? 'unknown')
            .trim()
            .toLowerCase()}`,
          displayName:
            socket.identity?.displayName ??
            controlledString(message.author ?? 'Unknown', `${label} author`, 128, { required: true }),
          color: controlledString(message.color ?? '#8a8a8a', `${label} color`, 16, { required: true }),
        };
    if (!actor) throw new Error(`${label} author account is unavailable`);
    if (!this.authStore.required) socket.localActor = actor;
    return actor;
  }

  notifyTicketOwner(action, actor, details = {}) {
    if (!this.documentId.startsWith('ticket-')) return;
    const ticketId = this.documentId.slice('ticket-'.length, this.documentId.indexOf(':'));
    try {
      const ticket = this.registry.ticketStore?.mutable(ticketId);
      this.registry.eventJournal?.append('ticket-activity', actor, [ticket?.creatorId], {
        ticketId,
        ticketTitle: ticket?.title ?? '',
        documentId: this.documentId,
        action,
        ...details,
      });
    } catch {
      /* ticket may have been removed concurrently */
    }
  }

  resolveRelativeRange(item) {
    if (item.orphaned) return null;
    try {
      const start = Y.createAbsolutePositionFromRelativePosition(
        Y.decodeRelativePosition(Buffer.from(item.startRelative, 'base64')),
        this.document,
      );
      const end = Y.createAbsolutePositionFromRelativePosition(
        Y.decodeRelativePosition(Buffer.from(item.endRelative, 'base64')),
        this.document,
      );
      const text = this.document.getText('content');
      if (!start || !end || start.type !== text || end.type !== text) return null;
      return { text, start: Math.min(start.index, end.index), end: Math.max(start.index, end.index) };
    } catch {
      return null;
    }
  }

  anchorSuggestionRange(suggestion, text, start, end) {
    suggestion.startRelative = Buffer.from(
      Y.encodeRelativePosition(Y.createRelativePositionFromTypeIndex(text, start, 0)),
    ).toString('base64');
    suggestion.endRelative = Buffer.from(
      Y.encodeRelativePosition(Y.createRelativePositionFromTypeIndex(text, end, -1)),
    ).toString('base64');
    delete suggestion.orphaned;
    captureReviewAnchor(this.document, suggestion);
  }

  appendDiscussionMessage(target, actor, message) {
    const next = newDiscussionMessage(target, actor, message);
    if (!next) return false;
    const previous = target.messages;
    const previousDeletedIds = target.deletedMessageIds;
    const compacted = withRoomForMessages(target, 1);
    target.messages = [...compacted.messages, next];
    target.deletedMessageIds = compacted.deletedMessageIds;
    try {
      this.assertMetadataBudget();
    } catch (error) {
      target.messages = previous;
      if (previousDeletedIds === undefined) delete target.deletedMessageIds;
      else target.deletedMessageIds = previousDeletedIds;
      throw error;
    }
    return true;
  }

  // The exact bytes persistSnapshot() writes: a compact estimate let changes near the
  // limit pass here and then fail every later save, including text saves.
  metadataJson() {
    return JSON.stringify(
      {
        schema: 3,
        reservations: this.reservations,
        commentThreads: this.commentThreads,
        suggestions: this.suggestions,
        gitBase: this.gitBase,
        ...minimalDeletedObjects(this),
      },
      null,
      2,
    );
  }

  assertMetadataBudget() {
    const bytes = byteLength(this.metadataJson());
    if (bytes > MAX_ROOM_METADATA_BYTES) {
      throw new ProtocolLimitError('Room metadata exceeds the persistence limit');
    }
  }

  receiveBinary(socket, update, authorise = () => {}) {
    if (this.registry.isUnavailableBranch(this.documentId)) {
      const branch = this.documentId.split(':', 1)[0];
      throw new ProtocolLimitError(
        'Branch merge is in progress or complete',
        this.registry.mergedBranches.has(branch) ? 4002 : 1013,
      );
    }
    const incoming = Uint8Array.from(update);
    if (incoming.byteLength === 0 || incoming.byteLength > MAX_CRDT_UPDATE_BYTES) {
      throw new ProtocolLimitError('CRDT update exceeds the per-message limit');
    }

    return this.enqueueMessage(() => {
      authorise();
      return auditDocumentEdit(this, socket, incoming, () => this.applyBinary(socket, incoming, authorise));
    });
  }

  async applyBinary(socket, incoming, authorise = () => {}) {
    authorise();
    // Yjs sends an empty update while completing a read-only synchronisation.
    if (incoming.byteLength === 2 && incoming[0] === 0 && incoming[1] === 0) return;
    requireDocumentEdit(currentDocumentActor(this.authStore, socket.identity), this.documentId);
    if (this.destroyed || socket.readyState !== WebSocket.OPEN) return;

    let projectedBytes = this.stateBudgetBytes + incoming.byteLength;
    if (projectedBytes > MAX_ROOM_STATE_BYTES) {
      throw new ProtocolLimitError('Document state exceeds the per-room limit');
    }
    this.registry.assertStateBudget(this, projectedBytes);

    // Every untrusted update is decoded in a worker before the main event loop
    // sees it. Large seeds additionally include the current state so the worker
    // can calculate the exact resulting room budget.
    const baseUpdate = incoming.byteLength >= 256 * 1024 ? Y.encodeStateAsUpdate(this.document) : null;
    try {
      const validation = await crdtValidator.validate(incoming, baseUpdate);
      if (baseUpdate) projectedBytes = validation.stateBytes;
    } catch (error) {
      if (error instanceof CrdtValidationError) {
        throw new ProtocolLimitError(error.message, error.code === 'crdt-validation-overloaded' ? 1013 : 1008);
      }
      throw error;
    }
    if (this.destroyed || socket.readyState !== WebSocket.OPEN) return;
    authorise();
    if (projectedBytes > MAX_ROOM_STATE_BYTES)
      throw new ProtocolLimitError('Document state exceeds the per-room limit');
    requireDocumentEdit(currentDocumentActor(this.authStore, socket.identity), this.documentId);
    this.registry.assertStateBudget(this, projectedBytes);

    Y.applyUpdate(this.document, incoming, socket);
    this.stateBudgetBytes = projectedBytes;
    this.lastAccessAt = Date.now();
  }

  receiveJson(socket, message, authorise = () => {}, afterSave) {
    return this.enqueueMessage(async () => {
      if (this.registry.isUnavailableBranch(this.documentId)) {
        const branch = this.documentId.split(':', 1)[0];
        throw new ProtocolLimitError(
          'Branch merge is in progress or complete',
          this.registry.mergedBranches.has(branch) ? 4002 : 1013,
        );
      }
      if (
        (isDiscussionWrite(message) || (socket.automationWrites && message.type === 'reservation-create')) &&
        message.requestId
      )
        return receiveDiscussionWrite(this, socket, message, authorise, afterSave);
      if (message?.type === 'reservation-update') {
        const requestId = controlledString(message.requestId, 'Reservation request id', 128, { required: true });
        const id = controlledString(message.id, 'Reservation id', 128, { required: true });
        let result;
        let applied = null;
        try {
          authorise();
          result = await auditDocumentControl(this, socket, message, () => {
            authorise();
            return (applied = this.applyJson(socket, message));
          });
        } catch (error) {
          console.error(`[server] reservation update rejected for ${this.documentId}: ${error?.message ?? error}`);
          // Resource limits keep closing the socket through the shared handler.
          if (error instanceof ProtocolLimitError) throw error;
          // A failed completion audit must not report an already broadcast save as lost.
          result =
            applied?.status === 'saved'
              ? applied
              : {
                  status: 'error',
                  message: 'Не удалось изменить бронь. Проверьте права, исполнителя, примечание и выделение.',
                };
        }
        if (result)
          sendWithBackpressure(socket, JSON.stringify({ type: 'reservation-update-result', requestId, id, ...result }));
        return;
      }
      authorise();
      // The audit log can wait for the disk; recheck write access (e.g. ticket archived) afterwards.
      return auditDocumentControl(this, socket, message, () => {
        authorise();
        return this.applyJson(socket, message);
      });
    });
  }

  enqueueMessage(operation) {
    const result = this.messageQueue.then(() => operation());
    this.messageQueue = result.catch(() => {});
    return result;
  }

  applyJson(socket, message) {
    if (this.destroyed || socket.readyState !== WebSocket.OPEN) return;
    if (!message || typeof message !== 'object' || Array.isArray(message)) {
      throw new ProtocolLimitError('Control message must be a JSON object');
    }
    requireDocumentControl(currentDocumentActor(this.authStore, socket.identity), this.documentId, message.type);
    if (message.type === 'disk-merge-check') {
      const requestId = controlledString(message.requestId, 'Disk merge request id', 128, { required: true });
      const expectedSharedHash = controlledString(message.sharedHash, 'Shared document hash', 64, { required: true });
      if (!/^[0-9a-f]{64}$/u.test(expectedSharedHash)) throw new ProtocolLimitError('Invalid shared document hash');
      const sharedText = this.document.getText('content').toString();
      const sharedHash = crypto.createHash('sha256').update(sharedText).digest('hex');
      if (sharedHash !== expectedSharedHash) {
        sendWithBackpressure(
          socket,
          JSON.stringify({ type: 'disk-merge-result', requestId, sharedHash, stale: true, conflicts: [] }),
        );
        return;
      }
      const baseText = decodeMergeText(sharedText, message.textPatches?.baseText);
      const externalText = decodeMergeText(sharedText, message.textPatches?.externalText);
      const personalText = decodeMergeText(sharedText, message.textPatches?.personalText);
      const resolutions = message.resolutions ?? {};
      if (
        !resolutions ||
        typeof resolutions !== 'object' ||
        Array.isArray(resolutions) ||
        Object.keys(resolutions).length > 1000
      )
        throw new ProtocolLimitError('Invalid disk merge resolutions');
      for (const [key, choice] of Object.entries(resolutions)) {
        controlledString(key, 'Disk merge key', 4096, { required: true });
        if (!['collaborative', 'external'].includes(choice)) throw new ProtocolLimitError('Invalid disk merge choice');
      }
      const revision = mergeStateRevision(baseText, sharedText, personalText, externalText);
      const result = evaluateDiskMerge({
        baseText,
        externalText,
        personalText,
        sharedText,
        initialUnknown: message.initialUnknown === true,
        resolutions: message.resolutionRevision === revision ? resolutions : {},
      });
      // Conflict IDs use the complete snapshots, never these bounded UI previews.
      result.conflicts = result.conflicts.map((conflict) => ({
        ...conflict,
        baseLine: truncateConflictText(conflict.baseLine),
        collaborativeLine: truncateConflictText(conflict.collaborativeLine),
        externalLine: truncateConflictText(conflict.externalLine),
      }));
      const wireResult = {
        mergeRevision: result.mergeRevision,
        conflicts: result.conflicts,
        ...(!result.conflicts.length
          ? {
              textPatches: {
                sharedText: encodeMergeText(sharedText, result.sharedText),
                personalText: encodeMergeText(sharedText, result.personalText),
              },
            }
          : {}),
      };
      const response = JSON.stringify({
        type: 'disk-merge-result',
        requestId,
        sharedHash,
        stale: false,
        ...wireResult,
      });
      if (byteLength(response) > MAX_MESSAGE_BYTES) {
        sendWithBackpressure(
          socket,
          JSON.stringify({
            type: 'disk-merge-result',
            requestId,
            sharedHash,
            stale: false,
            conflicts: [],
            code: 'EAW_MERGE_LIMIT',
            error: 'Результат проверки превышает лимит протокола; уменьшите объём одновременных изменений.',
          }),
        );
      } else sendWithBackpressure(socket, response);
      return;
    }
    if (message.type === 'git-conflict-resolve') {
      if (!this.gitConflict || !this.pendingGitSnapshot || !this.gitBase || this.gitBase.stale) return;
      // Applying a previous conflict decision does not confirm Git for clients joining a newer check.
      const key = controlledString(message.key, 'Git conflict key', 512, { required: true });
      const choice = controlledString(message.choice, 'Git conflict choice', 32, { required: true });
      if (!['collaborative', 'external'].includes(choice)) {
        throw new ProtocolLimitError('Git conflict choice is invalid');
      }
      const revision = DocumentRoom.prototype.canonicalConflictRevision.call(this);
      if (this.gitConflictRevision !== revision) this.gitConflictResolutions = {};
      if (
        !this.gitConflicts?.some((conflict) => conflict.key === key) ||
        message.conflictId !== mergeConflictId(revision, key)
      ) {
        const current = mergeLocalisationThreeWay(
          this.gitBase.text,
          this.document.getText('content').toString(),
          this.pendingGitSnapshot.text,
          this.gitConflictResolutions,
        );
        this.broadcastGitConflict(this.pendingGitSnapshot, current.conflicts, { gitChecked: false });
        return;
      }
      this.gitConflictResolutions[key] = choice;
      const merged = mergeLocalisationThreeWay(
        this.gitBase.text,
        this.document.getText('content').toString(),
        this.pendingGitSnapshot.text,
        this.gitConflictResolutions,
      );
      if (merged.conflicts.length > 0) {
        this.broadcastGitConflict(this.pendingGitSnapshot, merged.conflicts, { gitChecked: false });
      } else {
        this.finishCanonicalSnapshot(this.pendingGitSnapshot, merged, { gitChecked: false });
      }
      return;
    }
    if (message.type === 'presence') {
      const clientId = controlledString(message.clientId, 'Presence client id', 128, { required: true });
      const owner = this.presenceOwners.get(clientId);
      if (owner && owner !== socket) {
        throw new ProtocolLimitError('Presence id is already owned by another connection');
      }
      if (message.offline) {
        this.presences.delete(clientId);
        this.presenceLastSeen.delete(clientId);
        this.presenceOwners.delete(clientId);
        socket.presenceIds?.delete(clientId);
        this.broadcastJson({ type: 'presence-left', clientId }, socket);
      } else {
        if (!socket.presenceIds?.has(clientId) && (socket.presenceIds?.size ?? 0) >= MAX_PRESENCES_PER_CONNECTION) {
          throw new ProtocolLimitError('Connection has too many active presences');
        }
        socket.presenceIds ??= new Set();
        socket.presenceIds.add(clientId);
        this.presenceOwners.set(clientId, socket);
        const account = this.authStore.findDirectoryUser(socket.identity, socket.identity?.id);
        const presence = {
          type: 'presence',
          clientId,
          user: socket.identity?.displayName ?? String(message.user ?? 'Unknown'),
          color: account?.color ?? String(message.color ?? '#6aa9ff'),
          caretRelative: controlledString(message.caretRelative, 'Caret position', 4096),
          anchorRelative: controlledString(message.anchorRelative, 'Anchor position', 4096),
        };
        this.presences.set(clientId, presence);
        this.presenceLastSeen.set(clientId, Date.now());
        this.broadcastJson(presence, socket);
      }
      return;
    }

    if (message.type === 'reservation-update') return updateReservation(this, socket, message);

    if (message.type === 'reservation-create') {
      const id = controlledString(message.id, 'Reservation id', 128, { required: true });
      const startRelative = controlledString(message.startRelative, 'Reservation start', 4096, { required: true });
      const endRelative = controlledString(message.endRelative, 'Reservation end', 4096, { required: true });
      const initialKeys = Array.isArray(message.initialKeys) ? message.initialKeys : [];
      if (initialKeys.length > 1000) throw new ProtocolLimitError('Reservation contains too many keys');
      const existing = this.reservations.find((reservation) => reservation.id === id);
      if (socket.automationWrites) {
        if (existing) {
          return {
            status:
              existing.createdById === socket.identity?.id &&
              existing.comment === (message.comment ?? '') &&
              JSON.stringify(existing.initialKeys) === JSON.stringify(initialKeys)
                ? 'saved'
                : 'stale',
          };
        }
        if (this.deletedReservationIds.includes(id)) return { status: 'deleted' };
        const source = this.currentText();
        const range = resolveReviewRange(this.document, { startRelative, endRelative });
        if (!range || range.start === range.end || message.expectedRevision !== this.automationRevision(source)) {
          return { status: 'stale' };
        }
        const anchored = keysInsideRange(source, range.start, range.end);
        if (anchored.length !== 1 || initialKeys.length !== 1 || anchored[0] !== initialKeys[0])
          return { status: 'stale' };
      }
      if (!existing) {
        if (this.reservations.length >= MAX_RESERVATIONS_PER_ROOM) {
          throw new ProtocolLimitError('This document has reached its reservation limit');
        }
        const actor = this.authStore.required
          ? this.authStore.findDirectoryUser(socket.identity, socket.identity?.id)
          : {
              id: null,
              displayName:
                socket.identity?.displayName ??
                controlledString(message.createdBy ?? message.assignee ?? 'Unknown', 'Reservation creator', 128, {
                  required: true,
                }),
              color: controlledString(message.color ?? '#6aa9ff', 'Reservation color', 16, { required: true }),
            };
        if (!actor) throw new Error('Reservation creator account is unavailable');
        const assignee = this.authStore.required
          ? this.authStore.findDirectoryUser(socket.identity, message.assigneeId || actor.id)
          : {
              id: message.assigneeId
                ? controlledString(message.assigneeId, 'Reservation assignee id', 128, { required: true })
                : null,
              displayName: controlledString(message.assignee ?? actor.displayName, 'Reservation assignee', 128, {
                required: true,
              }),
              color: controlledString(
                message.assigneeColor ?? message.color ?? actor.color,
                'Reservation assignee color',
                16,
                { required: true },
              ),
            };
        if (!assignee) throw new Error('Reservation assignee account is unavailable');
        this.reservations.push({
          id,
          revision: 1,
          assigneeId: assignee.id,
          assignee: assignee.displayName,
          color: assignee.color,
          createdById: actor.id,
          createdBy: actor.displayName,
          comment: controlledString(message.comment, 'Reservation comment', 1024),
          startRelative,
          endRelative,
          initialKeys: initialKeys.map((key) => controlledString(key, 'Localisation key', 256, { required: true })),
        });
        try {
          this.assertMetadataBudget();
        } catch (error) {
          this.reservations.pop();
          throw error;
        }
        this.schedulePersist();
      }
      this.broadcastReservations();
      return socket.automationWrites ? { status: 'saved' } : undefined;
    }

    if (message.type === 'reservation-delete') {
      const id = controlledString(message.id, 'Reservation id', 128, { required: true });
      const previousLength = this.reservations.length;
      this.reservations = this.reservations.filter((reservation) => reservation.id !== id);
      if (this.reservations.length !== previousLength) {
        this.recordDeletedObject('deletedReservationIds', id);
        this.schedulePersist();
      }
      this.broadcastReservations();
      return;
    }

    const discussion = applyDiscussionControl(this, socket, message);
    if (discussion !== false) return discussion;

    if (message.type === 'suggestion-create') {
      const id = controlledString(message.id, 'Suggestion id', 128, { required: true });
      const existing = this.suggestions.find((suggestion) => suggestion.id === id);
      if (message.requestId) {
        const actor = this.actorFor(socket, message, 'Suggestion');
        if (existing) {
          return {
            status:
              existing.authorId === actor.id &&
              existing.originalText === message.originalText &&
              existing.replacementText === message.replacementText
                ? 'saved'
                : 'stale',
          };
        }
        if (this.deletedSuggestionIds.includes(id)) return { status: 'deleted' };
        const source = this.currentText();
        if (message.expectedRevision !== this.automationRevision(source)) return { status: 'stale' };
        const range = resolveReviewRange(this.document, message);
        if (!range || source.slice(range.start, range.end) !== message.originalText) return { status: 'stale' };
      }
      if (!existing) {
        if (this.suggestions.length >= MAX_SUGGESTIONS_PER_ROOM) {
          throw new ProtocolLimitError('This document has reached its suggestion limit');
        }
        const actor = this.actorFor(socket, message, 'Suggestion');
        const suggestion = newSuggestion(id, actor, message);
        captureReviewAnchor(this.document, suggestion);
        this.suggestions.push(suggestion);
        try {
          this.assertMetadataBudget();
        } catch (error) {
          this.suggestions.pop();
          throw error;
        }
        this.schedulePersist();
        this.notifyTicketOwner('suggestion-created', actor, { suggestionId: id });
      }
      this.broadcastReview();
      return message.requestId ? { status: 'saved' } : undefined;
    }

    if (message.type === 'suggestion-update') {
      const id = controlledString(message.id, 'Suggestion id', 128, { required: true });
      const suggestion = this.suggestions.find((item) => item.id === id);
      if (!suggestion || suggestion.status !== 'open') {
        throw new ProtocolLimitError('Suggestion is no longer editable');
      }
      const actor = this.actorFor(socket, message, 'Suggestion');
      const next = editableSuggestionDraft(suggestion, actor, message);
      const previous = {
        startRelative: suggestion.startRelative,
        endRelative: suggestion.endRelative,
        originalText: suggestion.originalText,
        replacementText: suggestion.replacementText,
        traceJson: suggestion.traceJson ?? '',
        anchorLocator: suggestion.anchorLocator,
        orphaned: suggestion.orphaned,
      };
      Object.assign(suggestion, next);
      delete suggestion.orphaned;
      captureReviewAnchor(this.document, suggestion);
      try {
        this.assertMetadataBudget();
      } catch (error) {
        Object.assign(suggestion, previous);
        if (!previous.orphaned) delete suggestion.orphaned;
        throw error;
      }
      this.schedulePersist();
      this.broadcastReview();
      return;
    }

    if (message.type === 'suggestion-accept') {
      const id = controlledString(message.id, 'Suggestion id', 128, { required: true });
      const suggestion = this.suggestions.find((item) => item.id === id);
      if (!suggestion || suggestion.status !== 'open') {
        this.broadcastReview();
        return;
      }
      const actor = this.actorFor(socket, message, 'Suggestion');
      const resolved = this.resolveRelativeRange(suggestion);
      const current = resolved?.text.toString().slice(resolved.start, resolved.end);
      const decision = {
        status: suggestion.status,
        decidedById: suggestion.decidedById,
        decidedBy: suggestion.decidedBy,
      };
      // Check the metadata budget before anyone can see the decision, so it is never
      // broadcast and then left unsaveable.
      const decide = (status) => {
        Object.assign(suggestion, { status, decidedById: actor.id, decidedBy: actor.displayName });
        try {
          this.assertMetadataBudget();
        } catch (error) {
          Object.assign(suggestion, decision);
          throw error;
        }
      };
      if (!resolved || current !== suggestion.originalText) {
        decide('stale');
        this.schedulePersist();
        this.broadcastReview();
        return;
      }
      const projectedBytes = projectedSuggestionStateBytes(
        this.document,
        resolved.start,
        resolved.end,
        suggestion.replacementText,
      );
      if (projectedBytes > MAX_ROOM_STATE_BYTES) {
        throw new ProtocolLimitError('Accepted suggestion would exceed the room state limit');
      }
      this.registry.assertStateBudget(this, projectedBytes);
      decide('accepted');
      this.registry.eventJournal?.append('suggestion-decision', actor, [suggestion.authorId], {
        documentId: this.documentId,
        suggestionId: suggestion.id,
        decision: 'accepted',
      });
      this.notifyTicketOwner('suggestion-accepted', actor, { suggestionId: suggestion.id });
      this.document.transact(
        () => {
          resolved.text.delete(resolved.start, resolved.end - resolved.start);
          if (suggestion.replacementText) resolved.text.insert(resolved.start, suggestion.replacementText);
          this.anchorSuggestionRange(
            suggestion,
            resolved.text,
            resolved.start,
            resolved.start + suggestion.replacementText.length,
          );
        },
        {
          socket,
          historyReason: 'suggestion',
          actor,
          suggestion: {
            id: suggestion.id,
            authorId: suggestion.authorId,
            author: suggestion.author,
            color: suggestion.color,
          },
        },
      );
      this.stateBudgetBytes = projectedBytes;
      this.schedulePersist();
      this.broadcastReview();
      return;
    }

    if (message.type === 'suggestion-revert') {
      const id = controlledString(message.id, 'Suggestion id', 128, { required: true });
      const suggestion = this.suggestions.find((item) => item.id === id);
      if (!suggestion || suggestion.status !== 'accepted') {
        this.broadcastReview();
        return;
      }
      const actor = this.actorFor(socket, message, 'Suggestion');
      const resolved = this.resolveRelativeRange(suggestion);
      const current = resolved?.text.toString().slice(resolved.start, resolved.end);
      if (!resolved || current !== suggestion.replacementText) {
        throw new ProtocolLimitError('Accepted suggestion can no longer be reverted because its text changed');
      }
      const projectedBytes = projectedSuggestionStateBytes(
        this.document,
        resolved.start,
        resolved.end,
        suggestion.originalText,
      );
      if (projectedBytes > MAX_ROOM_STATE_BYTES) {
        throw new ProtocolLimitError('Reverted suggestion would exceed the room state limit');
      }
      this.registry.assertStateBudget(this, projectedBytes);
      suggestion.status = 'open';
      suggestion.decidedById = null;
      suggestion.decidedBy = null;
      this.document.transact(
        () => {
          resolved.text.delete(resolved.start, resolved.end - resolved.start);
          if (suggestion.originalText) resolved.text.insert(resolved.start, suggestion.originalText);
          this.anchorSuggestionRange(
            suggestion,
            resolved.text,
            resolved.start,
            resolved.start + suggestion.originalText.length,
          );
        },
        { socket, historyReason: 'suggestion-revert', actor },
      );
      this.stateBudgetBytes = projectedBytes;
      this.schedulePersist();
      this.broadcastReview();
      return;
    }

    if (message.type === 'personal-projection-resolve') {
      const actor = this.actorFor(socket, message, 'Personal projection resolution');
      const key = controlledString(message.key, 'Personal conflict key', 4096, { required: true });
      if (!this.clientWritable(socket)) throw new ProtocolLimitError('Refresh Git before resolving personal conflicts');
      if (!this.history.resolvePersonalGitConflict(actor.id, key, message.choice, message.conflictId)) {
        throw new ProtocolLimitError('Personal conflict changed or choice is invalid');
      }
      this.schedulePersist();
      this.broadcastHistory();
      return;
    }

    if (message.type === 'personal-projection-set') {
      const actor = this.actorFor(socket, message, 'Personal projection update');
      if (!this.clientWritable(socket))
        throw new ProtocolLimitError('Refresh Git before updating the personal projection');
      const text = controlledText(message.text, 'Personal projection', MAX_ROOM_STATE_BYTES);
      const baseText = String(this.gitBase?.text ?? this.history.text(this.history.entries[0]?.id) ?? '');
      if (this.history.replacePersonalProjection(actor, text, baseText)) this.schedulePersist();
      return;
    }

    if (message.type === 'personal-projection-get') {
      const requestId = controlledString(message.requestId, 'Projection request id', 128, { required: true });
      const actor = this.actorFor(socket, message, 'Personal projection');
      const subjectAuthorId = controlledString(message.subjectAuthorId ?? actor.id, 'Projection author id', 256, {
        required: true,
      });
      const baseText = String(this.gitBase?.text ?? this.history.text(this.history.entries[0]?.id) ?? '');
      const gitBaseChanged = this.history.updateGitBase(baseText);
      const text = this.history.personalProjection(subjectAuthorId, baseText);
      if (gitBaseChanged) this.schedulePersist();
      const revision = crypto.createHash('sha256').update(text).digest('hex');
      const baseRevision = controlledString(message.baseRevision ?? '', 'Projection base revision', 128);
      let cache = this.personalProjectionCache.get(socket);
      if (!cache) {
        cache = new Map();
        this.personalProjectionCache.set(socket, cache);
      }
      const previous = cache.get(subjectAuthorId);
      const response = {
        type: 'personal-projection',
        documentId: this.documentId,
        requestId,
        subjectAuthorId,
        revision,
        contributors: this.history.contributors(),
        conflicts: this.history.conflicts(baseText, subjectAuthorId),
        gitConflicts: this.history.personalGitConflicts(subjectAuthorId),
      };
      const sharedRevision = controlledString(message.sharedRevision ?? '', 'Shared projection base', 64);
      const gitRevision = controlledString(message.gitBaseRevision ?? '', 'Git projection base', 64);
      const bases = [
        ...(sharedRevision ? [{ source: 'shared', revision: sharedRevision, text: this.currentText() }] : []),
        ...(gitRevision ? [{ source: 'git', revision: gitRevision, text: baseText }] : []),
      ].filter((base) => crypto.createHash('sha256').update(base.text).digest('hex') === base.revision);
      const identical = bases.find((base) => base.revision === revision);
      if (identical) {
        response.sameAs = identical.source;
        response.baseRevision = identical.revision;
      } else {
        if (baseRevision && previous?.revision === baseRevision) bases.push(previous);
        let best = null;
        const textBytes = Buffer.byteLength(text, 'utf8');
        let bestBytes = Infinity;
        for (const base of bases) {
          const { positionByte, deleteBytes, insertText } = computeSingleReplace(base.text, text) ?? {
            positionByte: 0,
            deleteBytes: 0,
            insertText: '',
          };
          const patch = {
            baseRevision: base.revision,
            ...(base.source ? { baseSource: base.source } : {}),
            patch: { positionByte, deleteBytes, insertBase64: Buffer.from(insertText, 'utf8').toString('base64') },
          };
          const bytes = Buffer.byteLength(JSON.stringify(patch), 'utf8');
          const smaller = base.source
            ? bytes < 4 * Math.ceil(textBytes / 3)
            : patch.patch.insertBase64.length < textBytes;
          if (smaller && bytes < bestBytes) {
            best = patch;
            bestBytes = bytes;
          }
        }
        if (best) Object.assign(response, best);
        else response.textBase64 = Buffer.from(text, 'utf8').toString('base64');
      }
      cache.delete(subjectAuthorId);
      cache.set(subjectAuthorId, { revision, text });
      while (cache.size > 8) cache.delete(cache.keys().next().value);
      sendWithBackpressure(socket, JSON.stringify(response));
      return;
    }

    if (message.type === 'history-get') {
      const id = controlledString(message.id, 'History version id', 128, { required: true });
      const text = this.history.text(id);
      if (text === null) throw new Error('History version no longer exists');
      // Base64 grows the text by a third; a frame over the limit would close the socket.
      // A plain Error reports the problem and keeps the connection.
      if (Math.ceil(Buffer.byteLength(text, 'utf8') / 3) * 4 + 1024 > MAX_MESSAGE_BYTES) {
        throw new Error('History version is too large to display; it can still be restored');
      }
      sendWithBackpressure(
        socket,
        JSON.stringify({
          type: 'history-version',
          documentId: this.documentId,
          id,
          textBase64: Buffer.from(text, 'utf8').toString('base64'),
        }),
      );
      return;
    }

    if (message.type === 'history-restore') {
      const id = controlledString(message.id, 'History version id', 128, { required: true });
      const expectedHeadId = controlledString(message.headId, 'History head id', 128, { required: true });
      const currentText = this.document.getText('content');
      // History skips texts over its size limit, so an unchanged head id alone does
      // not prove that no newer edit exists: the head must also match the live text.
      if (expectedHeadId !== this.history.headId() || this.history.text(expectedHeadId) !== currentText.toString()) {
        throw new ProtocolLimitError('Document changed after the history view was opened');
      }
      const restored = this.history.text(id);
      if (restored === null) throw new ProtocolLimitError('History version no longer exists');
      if (currentText.toString() === restored) return;
      const actor = this.actorFor(socket, message, 'History restoration');
      const prepared = this.prepareReplacement(restored);
      this.registry.assertStateBudget(this, prepared.stateBytes);
      this.replacePrepared(prepared, actor, 'restore');
      return;
    }

    if (message.type === 'suggestion-reject') {
      const id = controlledString(message.id, 'Suggestion id', 128, { required: true });
      const suggestion = this.suggestions.find((item) => item.id === id);
      if (suggestion && suggestion.status === 'open') {
        const actor = this.actorFor(socket, message, 'Suggestion');
        suggestion.status = 'rejected';
        suggestion.decidedById = actor.id;
        suggestion.decidedBy = actor.displayName;
        this.registry.eventJournal?.append('suggestion-decision', actor, [suggestion.authorId], {
          documentId: this.documentId,
          suggestionId: suggestion.id,
          decision: 'rejected',
        });
        this.notifyTicketOwner('suggestion-rejected', actor, { suggestionId: suggestion.id });
        this.schedulePersist();
      }
      this.broadcastReview();
      return;
    }

    if (message.type === 'suggestion-delete') {
      const id = controlledString(message.id, 'Suggestion id', 128, { required: true });
      const previousLength = this.suggestions.length;
      this.suggestions = this.suggestions.filter((item) => item.id !== id);
      if (this.suggestions.length !== previousLength) {
        this.recordDeletedObject('deletedSuggestionIds', id);
        this.schedulePersist();
      }
      this.broadcastReview();
      return;
    }

    throw new Error(`Unknown server message type: ${message.type}`);
  }

  broadcastReservations() {
    this.broadcastJson({
      type: 'reservations',
      documentId: this.documentId,
      reservations: this.activeReservations(),
    });
  }

  broadcastReview() {
    this.broadcastJson({
      type: 'review',
      documentId: this.documentId,
      commentThreads: publicDiscussionItems(this.commentThreads),
      suggestions: publicDiscussionItems(this.suggestions),
    });
  }

  broadcastHistory() {
    this.broadcastJson({
      type: 'history',
      documentId: this.documentId,
      entries: this.history.summaries(),
      headId: this.history.headId(),
    });
  }

  anonymiseUser(userId) {
    let changed = false;
    for (const reservation of this.reservations) {
      if (reservation.assigneeId === userId) {
        reservation.assigneeId = null;
        reservation.assignee = 'Deleted user';
        reservation.color = '#8a8a8a';
        changed = true;
      }
      if (reservation.createdById === userId) {
        reservation.createdById = null;
        reservation.createdBy = 'Deleted user';
        changed = true;
      }
    }
    const anonymiseDiscussion = (item) => {
      if (item.authorId === userId) {
        item.authorId = null;
        item.author = 'Deleted user';
        item.color = '#8a8a8a';
        changed = true;
      }
      for (const message of item.messages ?? []) {
        if (message.authorId !== userId) continue;
        message.authorId = null;
        message.author = 'Deleted user';
        message.color = '#8a8a8a';
        changed = true;
      }
      if (item.decidedById === userId) {
        item.decidedById = null;
        item.decidedBy = 'Deleted user';
        changed = true;
      }
    };
    for (const thread of this.commentThreads) anonymiseDiscussion(thread);
    for (const suggestion of this.suggestions) anonymiseDiscussion(suggestion);
    if (this.history.anonymise(userId)) changed = true;
    if (changed) {
      this.schedulePersist();
      this.broadcastReservations();
      this.broadcastReview();
    }
  }

  broadcastJson(message, excludedSocket = null) {
    const encoded = JSON.stringify(message);
    for (const client of this.clients) {
      if (client !== excludedSocket && client.readyState === WebSocket.OPEN) {
        sendWithBackpressure(client, encoded);
      }
    }
  }

  schedulePersist() {
    if (this.readOnly || this.destroyed || this.queuedPersist || this.persistRetryTimer) return;
    const write = () => this.persistInBackground();
    this.persistDeadlineTimer ??= setTimeout(write, PERSIST_DEADLINE_MILLISECONDS);
    clearTimeout(this.persistTimer);
    this.persistTimer = setTimeout(write, PERSIST_DEBOUNCE_MILLISECONDS);
  }

  persistInBackground() {
    void this.persist().catch((error) => {
      console.error(`[server] document persistence failed for ${this.hash}: ${error.code ?? error.message}`);
    });
  }

  clearScheduledPersist() {
    clearTimeout(this.persistTimer);
    clearTimeout(this.persistDeadlineTimer);
    clearTimeout(this.persistRetryTimer);
    this.persistTimer = null;
    this.persistDeadlineTimer = null;
    this.persistRetryTimer = null;
  }

  persist() {
    this.clearScheduledPersist();
    // A queued write takes its snapshot after the preceding write completes.
    if (this.queuedPersist) return this.queuedPersist;
    const write = this.persistPromise
      .catch(() => {})
      .then(async () => {
        this.queuedPersist = null;
        if (!this.destroyed) await this.persistSnapshot();
      })
      .catch((error) => {
        if (!this.destroyed && this.persistPromise === write) {
          this.clearScheduledPersist();
          this.persistRetryTimer = setTimeout(() => this.persistInBackground(), PERSIST_RETRY_MILLISECONDS);
          this.persistRetryTimer.unref();
        }
        throw error;
      });
    this.queuedPersist = write;
    this.persistPromise = write;
    return write;
  }

  async persistSnapshot() {
    const update = Buffer.from(Y.encodeStateAsUpdate(this.document));
    const persistedRevision = this.revision;
    if (update.length > MAX_ROOM_STATE_BYTES) {
      throw new ProtocolLimitError('Document state exceeds the persistence limit');
    }
    const metadata = this.metadataJson();
    if (byteLength(metadata) > MAX_ROOM_METADATA_BYTES) {
      throw new ProtocolLimitError('Room metadata exceeds the persistence limit');
    }
    const history = await this.history.serialiseAsync();
    await this.registry.persistRoom(this, update, metadata, history);
    if (this.revision === persistedRevision) this.stateBudgetBytes = update.length;
  }

  async flush() {
    await this.messageQueue;
    if (this.persistTimer || this.persistDeadlineTimer || this.persistRetryTimer) {
      await this.persist();
    }
    await this.persistPromise;
  }

  destroy() {
    if (this.destroyed) return;
    this.destroyed = true;
    this.clearScheduledPersist();
    if (this.presenceTimer) clearInterval(this.presenceTimer);
    this.presenceTimer = null;
    this.presences.clear();
    this.presenceLastSeen.clear();
    this.presenceOwners.clear();
    this.document.destroy();
  }
}
