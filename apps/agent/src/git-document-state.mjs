import { WebSocket } from 'ws';
import { documentUpdateForServer } from './document-sync-update.mjs';
import { currentGitFileBlob } from './git-ticket-context.mts';
import { preserveChangedFile } from './git-recovery.mts';
import { resetPersonalRequest, seedAttachedDocument } from './personal-document.mjs';

export function appendGitHead(binding, url) {
  if (binding.ticketId) return;
  const head = binding.hub.currentDocumentGitCommit();
  if (head) url.searchParams.set('head', head);
  try {
    const blob = currentGitFileBlob(binding.hub.options.repo, binding.relativePath);
    if (blob) url.searchParams.set('blob', blob);
  } catch {
    // A missing committed file is reported by the canonical server as file-outdated.
  }
}

export function applySyncedGit(binding, message) {
  binding.gitState = message.git ?? null;
  binding.gitWritable = !binding.gitState || ['current', 'branch-outdated'].includes(binding.gitState.status);
  return binding.gitWritable;
}

export function documentStatus(gitState) {
  if (!gitState || gitState.status === 'current') return 'online';
  if (gitState.status === 'checking') return 'git-checking';
  if (gitState.status === 'branch-outdated') return 'git-branch-outdated';
  if (gitState.status === 'branch-deleted') return 'git-branch-deleted';
  if (gitState.status === 'git-unavailable') return 'git-unavailable';
  if (gitState.status === 'conflict') return 'git-conflict';
  return 'git-file-outdated';
}

export function applySyncedMessage(binding, message) {
  binding.deliveryFailed = false;
  binding.reservationUpdates = message.reservationUpdates === true;
  binding.discussionUpdates = message.discussionUpdates === true;
  binding.reservations = new Map((message.reservations ?? []).map((item) => [item.id, item]));
  binding.commentThreads = new Map((message.commentThreads ?? []).map((item) => [item.id, item]));
  binding.suggestions = new Map((message.suggestions ?? []).map((item) => [item.id, item]));
  binding.reservationRevision += 1;
  binding.reviewRevision += 1;
  binding.history = message.history ?? [];
  binding.historyHeadId = message.historyHeadId ?? '';
  binding.presences = new Map((message.presences ?? []).map((item) => [item.clientId, item]));
  binding.canSeed = message.canSeed === true;
  applySyncedGit(binding, message);
  emitCanonicalConflicts(binding, message.git);
  if (message.identity?.displayName) binding.hub.updateIdentity(message.identity);
  binding.hub.updateDirectory(message.directory ?? []);
  binding.synced = true;
  seedAttachedDocument(binding);
  deliverPendingUpdate(binding);
  binding.emitDocumentStatus(documentStatus(binding.gitState));
  binding.emitHistory();
  binding.initialiseAttachedClients();
  if (binding.gitState?.status !== 'checking') binding.requestPersonalDocument();
  binding.localPresences.replay();
  binding.scheduleRefresh();
  if (binding.gitState?.status === 'checking') return;
  preserveChangedFile(binding, binding.gitState)
    .then((savedPath) => {
      if (!savedPath) return;
      for (const client of binding.clients)
        client.send({
          type: 'notice',
          message: `Сохранена копия локальных изменений: ${savedPath}`,
        });
    })
    .catch(() => {});
}

export function applyGitStatus(binding, message) {
  const wasWritable = binding.gitWritable;
  binding.gitState = message;
  binding.gitWritable = ['current', 'branch-outdated'].includes(message.status);
  binding.emitDocumentStatus(documentStatus(binding.gitState));
  emitCanonicalConflicts(binding, message);
  if (binding.gitWritable && !wasWritable && binding.localUpdatePending && !binding.pendingUpdateSent) {
    deliverPendingUpdate(binding);
  }
  if (binding.gitWritable !== wasWritable) binding.emitReservations();
  binding.initialiseAttachedClients();
  if (message.status === 'checking') return;
  binding.requestPersonalDocument();
  preserveChangedFile(binding, message)
    .then((savedPath) => {
      if (!savedPath) return;
      for (const client of binding.clients)
        client.send({
          type: 'notice',
          message: `Перед блокировкой сохранена копия локальных изменений: ${savedPath}`,
        });
    })
    .catch(() => {});
}

function deliverPendingUpdate(binding) {
  if (!binding.gitWritable) return;
  const update = documentUpdateForServer(binding.document, binding.serverStateVector, binding.localUpdatePending);
  if (!update) return;
  binding.socket.send(update);
  binding.pendingUpdateSent = true;
}

function emitCanonicalConflicts(binding, message) {
  for (const client of binding.clients) {
    for (const [absolutePath, state] of client.documents) {
      if (state.binding !== binding) continue;
      client.send({ type: 'externalConflictReset', path: absolutePath, source: 'canonical' });
      if (message?.status !== 'conflict') continue;
      for (const conflict of message.conflicts ?? [])
        client.send({
          type: 'externalConflict',
          path: absolutePath,
          source: 'canonical',
          conflictId: conflict.conflictId,
          key: conflict.key,
          label: conflict.label,
          detail: conflict.detail,
          baseLine: conflict.baseLine ?? '',
          collaborativeLine: conflict.collaborativeLine ?? '',
          externalLine: conflict.externalLine ?? '',
        });
    }
  }
}

export function reconnectForGitHead(binding) {
  if (binding.ticketId || binding.closing || binding.paused) return;
  binding.synced = false;
  resetPersonalRequest(binding);
  binding.gitWritable = false;
  binding.emitDocumentStatus('syncing');
  if (binding.socket?.readyState === WebSocket.OPEN || binding.socket?.readyState === WebSocket.CONNECTING) {
    binding.socket.close();
  } else binding.scheduleReconnect();
}

export function resolveCanonicalConflict(binding, message) {
  if (binding.gitState?.status !== 'conflict') return false;
  if (message.source && message.source !== 'canonical') return false;
  binding.socket?.send(
    JSON.stringify({
      type: 'git-conflict-resolve',
      key: String(message.key ?? ''),
      choice: String(message.choice ?? ''),
      conflictId: String(message.conflictId ?? ''),
    }),
  );
  return true;
}
