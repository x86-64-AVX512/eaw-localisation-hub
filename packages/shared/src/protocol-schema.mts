import { Buffer } from 'node:buffer';

type FieldSpec =
  | { kind: 'string'; maximumBytes: number; required: boolean }
  | { kind: 'integer'; minimum: number; maximum: number; required: boolean };
const text = (maximumBytes: number, required = true): FieldSpec => ({ kind: 'string', maximumBytes, required });
const integer = (maximum = Number.MAX_SAFE_INTEGER, required = true): FieldSpec => ({
  kind: 'integer',
  minimum: 0,
  maximum,
  required,
});

const pathField = text(32 * 1024);
const idField = text(256);
const base64Field = text(12 * 1024 * 1024);
const positionField = integer(0x7fffffff);

const clientSchemas: Readonly<Record<string, Record<string, FieldSpec>>> = Object.freeze({
  open: {
    path: pathField,
    textBase64: base64Field,
    ticketId: text(64, false),
    crdt: text(32, false),
    variants: text(32, false),
  },
  activate: { path: pathField, positionByte: positionField, anchorByte: positionField },
  deactivate: { path: pathField },
  close: { path: pathField },
  edit: { path: pathField, positionByte: positionField, deleteBytes: positionField, insertBase64: base64Field },
  snapshot: { path: pathField, textBase64: base64Field },
  reviewUpdate: { path: pathField, documentId: text(1024), updateBase64: base64Field },
  cursor: { path: pathField, positionByte: positionField, anchorByte: positionField },
  undo: { path: pathField },
  redo: { path: pathField },
  reservationCreate: {
    path: pathField,
    startByte: positionField,
    endByte: positionField,
    assigneeId: text(256, false),
    assignee: text(256, false),
    assigneeColor: text(32, false),
    comment: text(2048, false),
  },
  reservationDeleteAt: { path: pathField, positionByte: positionField },
  reservationUpdate: {
    path: pathField,
    id: idField,
    requestId: idField,
    expectedRevision: integer(),
    startByte: integer(0x7fffffff, false),
    endByte: integer(0x7fffffff, false),
    assigneeId: text(256, false),
    assignee: text(256, false),
    assigneeColor: text(32, false),
    comment: text(2048, false),
  },
  reservationDelete: { path: pathField, id: idField },
  commentCreate: {
    path: pathField,
    startByte: positionField,
    endByte: positionField,
    bodyBase64: base64Field,
    id: text(128, false),
    messageId: text(128, false),
    requestId: text(128, false),
  },
  commentReply: {
    path: pathField,
    id: idField,
    bodyBase64: base64Field,
    messageId: text(128, false),
    requestId: text(128, false),
  },
  discussionMessageUpdate: {
    path: pathField,
    id: idField,
    messageId: text(128),
    requestId: text(128),
    target: text(16),
    expectedRevision: integer(),
    bodyBase64: text(4096),
  },
  discussionMessageDelete: {
    path: pathField,
    id: idField,
    messageId: text(128),
    requestId: text(128),
    target: text(16),
    expectedRevision: integer(),
  },
  commentStatus: { path: pathField, id: idField, status: text(32) },
  commentDelete: { path: pathField, id: idField },
  suggestionCreate: {
    path: pathField,
    startByte: positionField,
    endByte: positionField,
    replacementBase64: base64Field,
    suggestionId: text(256, false),
    traceJson: text(64 * 1024, false),
  },
  suggestionUpdate: {
    path: pathField,
    startByte: positionField,
    endByte: positionField,
    replacementBase64: base64Field,
    suggestionId: idField,
    traceJson: text(64 * 1024, false),
  },
  suggestionReply: {
    path: pathField,
    id: idField,
    bodyBase64: base64Field,
    messageId: text(128, false),
    requestId: text(128, false),
  },
  suggestionAccept: { path: pathField, id: idField },
  suggestionRevert: { path: pathField, id: idField },
  suggestionReject: { path: pathField, id: idField },
  suggestionDelete: { path: pathField, id: idField },
  avatarSet: { path: pathField, avatarBase64: text(24 * 1024) },
  avatarDelete: { path: pathField },
  recoveryIssue: {},
  recoveryConfirm: { recoveryCode: text(256) },
  recoveryDiscard: {},
  externalConflictResolve: {
    path: pathField,
    key: text(4096),
    choice: text(32),
    source: text(32, false),
    conflictId: idField,
  },
  historyRequest: { path: pathField, id: idField },
  historyRestore: { path: pathField, id: idField, headId: idField },
  personalFileMaterialize: { path: pathField, mode: text(32) },
  personalFileSelectionSet: { path: pathField, changeId: text(4096), include: integer(1), revision: idField },
  personalConflictResolve: { path: pathField, key: text(4096), choice: text(32), conflictId: idField },
  documentVariantRequest: { path: pathField, authorId: idField, variantEpoch: text(64, false) },
  documentVariantsRequest: { path: pathField },
});

function validateField(message: Record<string, unknown>, name: string, specification: FieldSpec): void {
  const value = message[name];
  if (value === undefined) {
    if (specification.required) throw new TypeError(`Protocol field '${name}' is required`);
    return;
  }
  if (specification.kind === 'string') {
    if (typeof value !== 'string') throw new TypeError(`Protocol field '${name}' must be a string`);
    if (Buffer.byteLength(value, 'utf8') > specification.maximumBytes) {
      throw new RangeError(`Protocol field '${name}' exceeds its byte limit`);
    }
    return;
  }
  if (
    typeof value !== 'number' ||
    !Number.isSafeInteger(value) ||
    value < specification.minimum ||
    value > specification.maximum
  ) {
    throw new TypeError(`Protocol field '${name}' must be an integer in the accepted range`);
  }
}

export function validateClientMessage(message: Record<string, unknown>): Record<string, unknown> {
  if (!message || typeof message !== 'object' || Array.isArray(message)) {
    throw new TypeError('Review client message must be a JSON object');
  }
  if (typeof message.type !== 'string' || !message.type || Buffer.byteLength(message.type, 'utf8') > 64) {
    throw new TypeError("Protocol field 'type' must be a short non-empty string");
  }
  const originalSchema = clientSchemas[message.type];
  if (!originalSchema) throw new TypeError(`Unknown client message type: ${message.type}`);
  const schema =
    ['startByte', 'endByte', 'positionByte', 'anchorByte'].some((field) => field in originalSchema) &&
    message.type !== 'edit'
      ? { ...originalSchema, reviewAnchors: text(64 * 1024, false) }
      : originalSchema;
  if (Object.keys(message).length > Object.keys(schema).length + 1) {
    const known = new Set(['type', ...Object.keys(schema)]);
    const unknown = Object.keys(message).filter((key) => !known.has(key));
    if (unknown.length) throw new TypeError(`Unknown protocol field: ${unknown[0]}`);
  }
  for (const [name, specification] of Object.entries(schema)) validateField(message, name, specification);
  return message;
}

export const clientMessageTypes = Object.freeze(Object.keys(clientSchemas));

function serverRecord(value: unknown, label: string): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new TypeError(`${label} must be an object`);
  }
  return value as Record<string, unknown>;
}

function serverString(
  value: unknown,
  label: string,
  maximumBytes = 4096,
  { optional = false }: { optional?: boolean } = {},
): string {
  if (value == null && optional) return '';
  if (typeof value !== 'string' || Buffer.byteLength(value, 'utf8') > maximumBytes) {
    throw new TypeError(`${label} must be a bounded string`);
  }
  return value;
}

function serverInteger(value: unknown, label: string, maximum = Number.MAX_SAFE_INTEGER): number {
  if (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0 || value > maximum) {
    throw new TypeError(`${label} must be a bounded integer`);
  }
  return value;
}

function serverArray(value: unknown, label: string, maximumItems: number): unknown[] {
  if (!Array.isArray(value) || value.length > maximumItems) {
    throw new TypeError(`${label} must be a bounded array`);
  }
  return value;
}

function validateDirectoryUser(value: unknown): void {
  const user = serverRecord(value, 'Directory user');
  serverString(user.id, 'Directory user id', 256);
  serverString(user.displayName, 'Directory display name', 256);
  serverString(user.color, 'Directory color', 32);
  serverString(user.avatarBase64 ?? '', 'Directory avatar', 24 * 1024);
  if (user.roles !== undefined) {
    for (const role of serverArray(user.roles, 'Directory roles', 8)) serverString(role, 'Directory role', 64);
  }
}

function validateIdentity(value: unknown): void {
  const identity = serverRecord(value, 'Identity');
  serverString(identity.id, 'Identity id', 256);
  serverString(identity.displayName, 'Identity display name', 256, { optional: true });
  serverString(identity.avatarBase64 ?? '', 'Identity avatar', 24 * 1024);
  for (const role of serverArray(identity.roles ?? [], 'Identity roles', 8)) serverString(role, 'Identity role', 64);
}

function validatePresence(value: unknown): void {
  const presence = serverRecord(value, 'Presence');
  serverString(presence.clientId, 'Presence client id', 256);
  serverString(presence.user, 'Presence user', 256);
  serverString(presence.color, 'Presence color', 32);
  serverString(presence.caretRelative, 'Presence caret', 4096);
  serverString(presence.anchorRelative, 'Presence anchor', 4096);
}

function validateReservation(value: unknown): void {
  const reservation = serverRecord(value, 'Reservation');
  serverString(reservation.id, 'Reservation id', 256);
  if (reservation.revision !== undefined)
    serverInteger(reservation.revision, 'Reservation revision', Number.MAX_SAFE_INTEGER);
  serverString(reservation.assignee, 'Reservation assignee', 256);
  serverString(reservation.color, 'Reservation color', 32);
  serverString(reservation.startRelative, 'Reservation start', 4096);
  serverString(reservation.endRelative, 'Reservation end', 4096);
  serverArray(reservation.initialKeys ?? [], 'Reservation keys', 1000).forEach((key) =>
    serverString(key, 'Reservation key', 4096),
  );
}

function validateDiscussionMessage(value: unknown): void {
  const message = serverRecord(value, 'Discussion message');
  serverString(message.author, 'Discussion author', 256);
  serverString(message.color, 'Discussion color', 32);
  serverString(message.body, 'Discussion body', 2048);
  if (message.revision !== undefined) serverInteger(message.revision, 'Discussion revision', Number.MAX_SAFE_INTEGER);
  if (message.deleted !== undefined && typeof message.deleted !== 'boolean')
    throw new TypeError('Invalid discussion deletion');
  if (message.mergeConflict !== undefined && typeof message.mergeConflict !== 'boolean')
    throw new TypeError('Invalid discussion conflict marker');
  if (message.editedAt !== undefined) serverString(message.editedAt, 'Discussion edit date', 64);
  if (message.branchMergeBase !== undefined) {
    const base = serverRecord(message.branchMergeBase, 'Discussion merge base');
    for (const field of ['origin', 'source', 'target']) {
      if (!/^[0-9a-f]{64}$/u.test(serverString(base[field], 'Discussion merge fingerprint', 64))) {
        throw new TypeError('Invalid discussion merge fingerprint');
      }
    }
  }
  serverString(message.createdAt ?? '', 'Discussion date', 64);
}

function validateReviewItem(value: unknown, kind: string): void {
  const item = serverRecord(value, kind);
  serverString(item.id, `${kind} id`, 256);
  serverString(item.author, `${kind} author`, 256);
  serverString(item.color, `${kind} color`, 32);
  serverString(item.status, `${kind} status`, 32);
  serverString(item.createdAt ?? '', `${kind} date`, 64);
  serverString(item.startRelative, `${kind} start`, 4096);
  serverString(item.endRelative, `${kind} end`, 4096);
  for (const message of serverArray(item.messages ?? [], `${kind} messages`, 100)) validateDiscussionMessage(message);
  if (item.deletedMessageIds !== undefined) {
    for (const id of serverArray(item.deletedMessageIds, `${kind} deletion history`, 4096))
      serverString(id, 'Deleted message id', 128);
  }
  if (item.deletionHistoryBlocked !== undefined && typeof item.deletionHistoryBlocked !== 'boolean')
    throw new TypeError('Invalid discussion history flag');
  if (item.mergeOverflowIds !== undefined) {
    for (const id of serverArray(item.mergeOverflowIds, `${kind} overflow history`, 4096))
      serverString(id, 'Overflow message id', 128);
  }
  if (item.mergeOverflowBlocked !== undefined && typeof item.mergeOverflowBlocked !== 'boolean')
    throw new TypeError('Invalid discussion overflow flag');
  if (kind === 'Suggestion') {
    serverString(item.originalText, 'Suggestion original text', 16 * 1024);
    serverString(item.replacementText, 'Suggestion replacement text', 16 * 1024);
    serverString(item.traceJson ?? '', 'Suggestion trace', 64 * 1024);
  }
}

function validateHistoryEntry(value: unknown): void {
  const entry = serverRecord(value, 'History entry');
  serverString(entry.id, 'History id', 256);
  serverString(entry.author, 'History author', 256);
  serverString(entry.color, 'History color', 32);
  serverString(entry.reason, 'History reason', 32);
  serverString(entry.createdAt, 'History creation date', 64);
  serverString(entry.updatedAt, 'History update date', 64);
  if (entry.suggestionAuthor !== undefined) {
    serverString(entry.suggestionAuthor, 'Suggestion author', 256);
    serverString(entry.suggestionAuthorId ?? '', 'Suggestion author id', 256);
    serverString(entry.suggestionColor ?? '', 'Suggestion author color', 32);
    serverString(entry.suggestionId ?? '', 'Suggestion id', 256);
  }
}

export function validateServerMessage(message: Record<string, unknown>): Record<string, unknown> {
  serverRecord(message, 'Server message');
  const type = serverString(message.type, 'Server message type', 64);
  if (type === 'tickets-changed') {
    serverString(message.revision, 'Ticket catalog revision', 64);
    return message;
  }
  if (type === 'synced') {
    if (message.discussionUpdates !== undefined && typeof message.discussionUpdates !== 'boolean')
      throw new TypeError('Invalid discussion capability');
    if (message.reservationUpdates !== undefined && typeof message.reservationUpdates !== 'boolean') {
      throw new TypeError('Reservation update capability must be boolean');
    }
    if (
      typeof message.protocol !== 'number' ||
      !Number.isSafeInteger(message.protocol) ||
      message.protocol < 0 ||
      message.protocol > 1000
    ) {
      throw new TypeError('Server protocol version must be an integer');
    }
    serverString(message.version, 'Server version', 64);
    serverString(message.documentId, 'Server document id', 1024);
    if (typeof message.canSeed !== 'boolean') throw new TypeError('Server canSeed must be boolean');
    for (const item of serverArray(message.reservations, 'Server reservations', 500)) validateReservation(item);
    for (const item of serverArray(message.commentThreads, 'Server comments', 500)) validateReviewItem(item, 'Comment');
    for (const item of serverArray(message.suggestions, 'Server suggestions', 500))
      validateReviewItem(item, 'Suggestion');
    for (const item of serverArray(message.history ?? [], 'Server history', 100)) validateHistoryEntry(item);
    serverString(message.historyHeadId ?? '', 'History head id', 256);
    for (const item of serverArray(message.presences, 'Server presences', 256)) validatePresence(item);
    for (const item of serverArray(message.directory, 'Server directory', 256)) validateDirectoryUser(item);
    if (message.identity !== null) validateIdentity(message.identity);
    if (message.git !== null && message.git !== undefined) {
      const git = serverRecord(message.git, 'Server Git state');
      serverString(git.status, 'Git status', 32);
      serverString(git.branch, 'Git branch', 256);
      serverString(git.localHead ?? '', 'Local Git head', 128);
      serverString(git.remoteHead, 'Remote Git head', 128);
      serverString(git.localBlob ?? '', 'Local Git blob', 128);
      serverString(git.remoteBlob ?? '', 'Remote Git blob', 128);
      serverString(git.reason ?? '', 'Git status reason', 64);
      for (const file of serverArray(git.changedFiles ?? [], 'Changed Git files', 500)) {
        serverString(file, 'Changed Git file', 1024);
      }
      if (typeof git.checkedAt !== 'number' || !Number.isSafeInteger(git.checkedAt) || git.checkedAt < 0)
        throw new TypeError('Git check date must be an integer');
    }
    return message;
  }
  if (type === 'git-status') {
    serverString(message.status, 'Git status', 32);
    serverString(message.branch, 'Git branch', 256);
    serverString(message.localHead ?? '', 'Local Git head', 128);
    serverString(message.remoteHead, 'Remote Git head', 128);
    serverString(message.localBlob ?? '', 'Local Git blob', 128);
    serverString(message.remoteBlob ?? '', 'Remote Git blob', 128);
    serverString(message.reason ?? '', 'Git status reason', 64);
    for (const file of serverArray(message.changedFiles ?? [], 'Changed Git files', 500)) {
      serverString(file, 'Changed Git file', 1024);
    }
    for (const value of serverArray(message.conflicts ?? [], 'Git conflicts', 1000)) {
      const conflict = serverRecord(value, 'Git conflict');
      serverString(conflict.conflictId, 'Git conflict id', 256);
      serverString(conflict.key, 'Git conflict key', 512);
      serverString(conflict.label, 'Git conflict label', 1024);
      serverString(conflict.detail, 'Git conflict detail', 4096);
      serverString(conflict.baseLine ?? '', 'Git conflict base line', 64 * 1024);
      serverString(conflict.collaborativeLine ?? '', 'Git conflict collaborative line', 64 * 1024);
      serverString(conflict.externalLine ?? '', 'Git conflict external line', 64 * 1024);
    }
    serverString(message.message ?? '', 'Git status message', 4096);
    return message;
  }
  if (type === 'disk-merge-result') {
    serverString(message.requestId, 'Disk merge request id', 128);
    serverString(message.sharedHash, 'Disk merge shared hash', 64);
    if (typeof message.stale !== 'boolean') throw new TypeError('Disk merge stale flag must be boolean');
    serverString(message.error ?? '', 'Disk merge error', 4096);
    const diskConflicts = serverArray(message.conflicts, 'Disk merge conflicts', 1000);
    for (const value of diskConflicts) {
      const conflict = serverRecord(value, 'Disk merge conflict');
      serverString(conflict.conflictId, 'Disk merge conflict id', 256);
      serverString(conflict.key, 'Disk merge conflict key', 4096);
      serverString(conflict.label, 'Disk merge conflict label', 4096);
      for (const field of ['baseLine', 'collaborativeLine', 'externalLine']) {
        serverString(conflict[field] ?? '', 'Disk merge conflict text', 64 * 1024);
      }
    }
    if (!message.stale && !diskConflicts.length && !message.error) {
      const patches = serverRecord(message.textPatches, 'Disk merge patches');
      for (const field of ['sharedText', 'personalText']) {
        const patch = serverRecord(patches[field], 'Disk merge patch');
        serverInteger(patch.positionByte, 'Disk patch position', 0x7fffffff);
        serverInteger(patch.deleteBytes, 'Disk patch deletion', 0x7fffffff);
        serverString(patch.insertBase64, 'Disk patch insertion', 16 * 1024 * 1024);
        if (!['utf8', 'gzip'].includes(String(patch.encoding))) throw new TypeError('Invalid disk patch encoding');
      }
    }
    if (!message.stale && !message.error) serverString(message.mergeRevision, 'Disk merge revision', 64);
    return message;
  }
  if (type === 'reservation-update-result') {
    serverString(message.requestId, 'Reservation request id', 256);
    serverString(message.id, 'Reservation id', 256);
    if (!['saved', 'stale', 'deleted', 'error'].includes(String(message.status)))
      throw new TypeError('Invalid reservation update status');
    if (message.status === 'saved') serverInteger(message.revision, 'Reservation revision', Number.MAX_SAFE_INTEGER);
    serverString(message.message, 'Reservation update error', 2048, { optional: true });
    return message;
  }
  if (type === 'reservations') {
    serverString(message.documentId, 'Server document id', 1024);
    for (const item of serverArray(message.reservations, 'Server reservations', 500)) validateReservation(item);
    return message;
  }
  if (type === 'discussion-result') {
    serverString(message.requestId, 'Discussion request id', 128);
    serverString(message.id, 'Discussion id', 256);
    if (!['saved', 'stale', 'deleted', 'error'].includes(String(message.status)))
      throw new TypeError('Invalid discussion result');
    if (message.revision !== undefined) serverInteger(message.revision, 'Discussion revision', Number.MAX_SAFE_INTEGER);
    serverString(message.message ?? '', 'Discussion error', 2048);
    serverString(message.code, 'Discussion error code', 128, { optional: true });
    return message;
  }
  if (type === 'review') {
    serverString(message.documentId, 'Server document id', 1024);
    for (const item of serverArray(message.commentThreads, 'Server comments', 500)) validateReviewItem(item, 'Comment');
    for (const item of serverArray(message.suggestions, 'Server suggestions', 500))
      validateReviewItem(item, 'Suggestion');
    return message;
  }
  if (type === 'directory') {
    for (const item of serverArray(message.users, 'Server directory', 256)) validateDirectoryUser(item);
    return message;
  }
  if (type === 'presence') {
    validatePresence(message);
    return message;
  }
  if (type === 'presence-left') {
    serverString(message.clientId, 'Presence client id', 256);
    return message;
  }
  if (type === 'history') {
    serverString(message.documentId, 'Server document id', 1024);
    serverString(message.headId, 'History head id', 256);
    for (const item of serverArray(message.entries, 'Server history', 100)) validateHistoryEntry(item);
    return message;
  }
  if (type === 'history-version') {
    serverString(message.documentId, 'Server document id', 1024);
    serverString(message.id, 'History id', 256);
    serverString(message.textBase64, 'History text', 12 * 1024 * 1024);
    return message;
  }
  if (type === 'personal-projection') {
    serverString(message.documentId, 'Server document id', 1024);
    serverString(message.requestId, 'Projection request id', 128);
    serverString(message.subjectAuthorId, 'Projection author id', 256);
    serverString(message.revision ?? '', 'Projection revision', 128);
    serverString(message.baseRevision ?? '', 'Projection base revision', 128);
    const isBaseSource = (value: unknown) => value === 'shared' || value === 'git';
    if (message.sameAs !== undefined || message.baseSource !== undefined) {
      if (
        !/^[a-f0-9]{64}$/u.test(String(message.baseRevision)) ||
        !/^[a-f0-9]{64}$/u.test(String(message.revision)) ||
        message.textBase64 !== undefined ||
        (message.sameAs !== undefined
          ? !isBaseSource(message.sameAs) || message.patch !== undefined || message.baseSource !== undefined
          : !isBaseSource(message.baseSource) || message.patch === undefined)
      ) {
        throw new TypeError('Invalid compact projection');
      }
    }
    if (message.patch !== undefined) {
      const patch = serverRecord(message.patch, 'Projection patch');
      serverInteger(patch.positionByte, 'Projection patch position', 0x7fffffff);
      serverInteger(patch.deleteBytes, 'Projection patch deletion', 0x7fffffff);
      serverString(patch.insertBase64 ?? '', 'Projection patch insertion', 12 * 1024 * 1024);
    } else if (message.sameAs === undefined) serverString(message.textBase64, 'Projection text', 12 * 1024 * 1024);
    for (const value of serverArray(message.gitConflicts ?? [], 'Personal Git conflicts', 1000)) {
      const conflict = serverRecord(value, 'Personal Git conflict');
      serverString(conflict.id, 'Personal Git conflict id', 256);
      serverString(conflict.key, 'Personal Git conflict key', 4096);
      serverString(conflict.label, 'Personal Git conflict label', 4096);
      for (const field of ['baseLine', 'collaborativeLine', 'externalLine']) {
        serverString(conflict[field] ?? '', 'Personal Git conflict text', 64 * 1024);
      }
    }
    for (const value of serverArray(message.contributors ?? [], 'Projection contributors', 256)) {
      const contributor = serverRecord(value, 'Projection contributor');
      serverString(contributor.id, 'Projection contributor id', 256);
      serverString(contributor.displayName, 'Projection contributor name', 256);
    }
    for (const value of serverArray(message.conflicts ?? [], 'Projection conflicts', 1000)) {
      const conflict = serverRecord(value, 'Projection conflict');
      serverString(conflict.key, 'Projection conflict key', 4096);
      serverString(conflict.baseLine ?? '', 'Projection conflict base', 64 * 1024);
      for (const variant of serverArray(conflict.variants ?? [], 'Projection conflict variants', 64)) {
        const item = serverRecord(variant, 'Projection conflict variant');
        serverString(item.authorId, 'Projection conflict author id', 256);
        serverString(item.author, 'Projection conflict author', 256);
        serverString(item.line ?? '', 'Projection conflict line', 64 * 1024);
      }
    }
    return message;
  }
  if (type === 'error') {
    serverString(message.message ?? '', 'Server error', 64 * 1024);
    serverString(message.code, 'Server error code', 128, { optional: true });
    return message;
  }
  if (type === 'sync-flushed') {
    serverString(message.requestId, 'Sync flush request id', 128);
    return message;
  }
  throw new TypeError(`Unknown server message type: ${type}`);
}
