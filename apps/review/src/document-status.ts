import { uiText } from '../../../packages/shared/src/ui-language.mts';
import { canEditDocument } from '../../../packages/shared/src/document-permissions.mts';

interface DocumentStatusMessage {
  status: string;
  reason?: string;
  branch?: string;
  changedFiles?: string[];
  message?: string;
}

interface DocumentStatusState {
  path?: string;
  workspace: string;
  ready: boolean;
  readyDocumentId?: string;
  documentReadyOnReconnect?: boolean;
  documentView?: string;
  ticket?: { id?: string; status?: string } | null;
  roles?: string[];
  relativePath?: string;
}

export function currentDocumentId(state: Pick<DocumentStatusState, 'workspace' | 'relativePath' | 'ticket'>): string {
  if (!state.relativePath) return '';
  if (state.ticket?.id) return `ticket-${state.ticket.id}:${state.relativePath}`;
  return state.workspace ? `${state.workspace}:${state.relativePath}` : '';
}

export function acceptDocumentReady(
  message: { documentId?: string; workspace?: string },
  state: DocumentStatusState,
): boolean {
  const expectedId = currentDocumentId(state);
  if (
    (message.workspace && state.workspace && message.workspace !== state.workspace) ||
    (message.documentId && expectedId && message.documentId !== expectedId)
  ) {
    return false;
  }
  state.ready = true;
  state.readyDocumentId = message.documentId || expectedId || state.path || '';
  return true;
}

export function applyDocumentStatus(
  message: DocumentStatusMessage,
  state: DocumentStatusState,
  editor: { updateOptions: (options: { readOnly: boolean }) => void },
  setStatus: (status: string) => void,
): void {
  const writable = ['online', 'git-branch-outdated'].includes(message.status);
  const expectedId = currentDocumentId(state);
  const branchMatches = !message.branch || Boolean(state.ticket?.id) || message.branch === state.workspace;
  if (!writable) state.ready = false;
  else if (
    !state.documentReadyOnReconnect &&
    state.readyDocumentId &&
    branchMatches &&
    (!expectedId || state.readyDocumentId === expectedId)
  ) {
    state.ready = true;
  }
  const branchNotice = document.querySelector<HTMLElement>('#git-branch-notice');
  const filesNotice = document.querySelector<HTMLElement>('#git-files-notice');
  const fileBlock = document.querySelector<HTMLElement>('#git-file-block');
  if (!branchNotice || !filesNotice || !fileBlock) throw new Error(uiText('Не найдены элементы состояния документа.'));
  const gitRelated = [
    'git-branch-outdated',
    'git-file-outdated',
    'git-conflict',
    'git-branch-deleted',
    'git-unavailable',
    'git-branch-merged',
  ].includes(message.status);
  const blocked = [
    'git-file-outdated',
    'git-conflict',
    'git-branch-deleted',
    'git-unavailable',
    'git-branch-merged',
  ].includes(message.status);
  const reason =
    message.reason === 'local-file-not-in-head'
      ? uiText('Файл отсутствует в локальном HEAD или ещё не был добавлен в Git.')
      : message.reason === 'file-blob-differs'
        ? uiText('Git-содержимое этого файла отличается от канонической версии сервера.')
        : '';
  branchNotice.hidden = !gitRelated;
  branchNotice.textContent =
    message.status === 'git-branch-merged'
      ? uiText('Ветка {0} влита в general-dev.', message.branch || state.workspace)
      : message.status === 'git-branch-deleted'
        ? uiText('Ветка {0} удалена без подтверждённого слияния с general-dev.', message.branch || state.workspace)
        : message.status === 'git-unavailable'
          ? uiText('Канонический Git временно недоступен.')
          : gitRelated
            ? uiText(
                'В ветке {0} появился новый коммит. Обновите репозиторий через GitHub Desktop.',
                message.branch || state.workspace,
              )
            : '';
  const changedFiles = Array.isArray(message.changedFiles) ? message.changedFiles : [];
  filesNotice.hidden = !gitRelated || changedFiles.length === 0;
  filesNotice.textContent = changedFiles.length
    ? uiText('В новом коммите изменены файлы локализации: {0}', changedFiles.join(', '))
    : '';
  fileBlock.hidden = !blocked;
  fileBlock.textContent =
    message.status === 'git-conflict'
      ? uiText(
          'Новый Git-коммит конфликтует с совместными изменениями этого файла. Редактирование заблокировано до разрешения конфликта.',
        )
      : message.status === 'git-branch-merged'
        ? uiText('Комментарии и тикеты перенесены в general-dev. Переключите локальный Git на general-dev.')
        : message.status === 'git-branch-deleted'
          ? uiText('Комната и тикеты сохранены. Восстановите ветку или перенесите работу после проверки слияния.')
          : message.status === 'git-unavailable'
            ? uiText('Связь с каноническим Git потеряна. Редактирование возобновится после восстановления связи.')
            : blocked
              ? uiText(
                  'На этот файл вышел новый коммит. Редактирование заблокировано – обновите репозиторий через GitHub Desktop.',
                )
              : '';
  if (blocked && reason) fileBlock.textContent += ` ${reason}`;
  if (!state.ready) editor.updateOptions({ readOnly: true });
  else if (writable) {
    editor.updateOptions({
      readOnly:
        (state.documentView ?? 'shared') !== 'shared' ||
        ['applied', 'closed'].includes(state.ticket?.status ?? '') ||
        !canEditDocument(state, state.relativePath ?? ''),
    });
  }
  setStatus(
    message.status === 'git-checking'
      ? uiText('Проверка Git…')
      : message.status === 'online'
        ? state.ready
          ? uiText('Совместный документ подключён')
          : uiText('Сверка локального файла…')
        : message.status === 'git-branch-outdated'
          ? state.ready
            ? uiText('Доступен новый Git-коммит; текущий файл можно редактировать')
            : uiText('Сверка локального файла…')
          : blocked
            ? uiText('Git-версия этого файла не актуальна; обновите её в GitHub Desktop')
            : message.status === 'file-unavailable'
              ? message.message || uiText('Файл отсутствует в текущей ветке')
              : message.status === 'crdt-desynced'
                ? message.message || uiText('Требуется повторная синхронизация вкладки')
                : message.status === 'offline'
                  ? uiText('Сервер недоступен – Agent продолжит переподключение')
                  : message.status === 'unauthorized'
                    ? uiText('Сервер отклонил авторизацию')
                    : uiText('Синхронизация…'),
  );
}
