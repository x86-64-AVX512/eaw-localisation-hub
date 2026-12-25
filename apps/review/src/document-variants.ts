import { uiText, uiMessage } from '../../../packages/shared/src/ui-language.mts';
import { byteToUtf16, decodeBase64 } from './review-utilities.ts';
import { canEditDocument } from '../../../packages/shared/src/document-permissions.mts';
import { confirmAction } from './confirm-action.ts';
import { copyTextToClipboard } from './copy-text.ts';
import { requiredElement } from './dom-elements.ts';
import type {
  DocumentVariants,
  DocumentVariantsOptions,
  DocumentVariantsPayload,
  LocalSelection,
  VariantTexts,
} from './document-variants-types.ts';

export function variantTexts(
  previous: DocumentVariants | null,
  payload: DocumentVariantsPayload,
  reviewText: string | null = null,
): VariantTexts {
  const patch = payload.minePatch;
  const patchCurrent = patch && previous && previous.mineRevision === payload.mineBaseRevision;
  const git = payload.gitBase64 !== undefined ? decodeBase64(payload.gitBase64) : (previous?.git ?? '');
  const mine =
    payload.mineFromGit === true
      ? git
      : patchCurrent
        ? previous.mine.slice(0, byteToUtf16(previous.mine, patch.positionByte)) +
          decodeBase64(patch.insertBase64) +
          previous.mine.slice(byteToUtf16(previous.mine, patch.positionByte + patch.deleteBytes))
        : payload.mineBase64 !== undefined
          ? decodeBase64(payload.mineBase64)
          : (previous?.mine ?? '');
  return {
    shared:
      reviewText ??
      (payload.sharedBase64 !== undefined ? decodeBase64(payload.sharedBase64) : (previous?.shared ?? '')),
    mine,
    mineRevision:
      patchCurrent || payload.mineBase64 !== undefined || payload.mineFromGit === true
        ? (payload.mineRevision ?? '')
        : (previous?.mineRevision ?? ''),
    minePatchMissed: Boolean(
      (patch && !patchCurrent) || (payload.mineFromGit === true && payload.gitBase64 === undefined && !previous),
    ),
    git,
  };
}

export function retainedAuthorPreviews(previous: DocumentVariants | null, texts: VariantTexts): Map<string, string> {
  return previous?.shared === texts.shared && previous?.git === texts.git ? previous.authors : new Map();
}

export function createDocumentVariants({
  monaco,
  state,
  editor,
  send,
  showToast,
  beforeChange,
  afterChange,
  onChanged,
}: DocumentVariantsOptions) {
  const selector = requiredElement<HTMLSelectElement>('#document-view');
  const openButton = requiredElement<HTMLButtonElement>('#personal-file-open');
  const dialog = requiredElement<HTMLDialogElement>('#personal-file-dialog');
  const message = requiredElement<HTMLElement>('#personal-file-message');
  const notice = requiredElement<HTMLElement>('#local-file-notice');
  const selectionsElement = requiredElement<HTMLElement>('#personal-file-selections');
  const conflictsElement = document.createElement('div');
  conflictsElement.className = 'personal-git-conflicts';
  message.after(conflictsElement);
  const selectionDecorations = editor.createDecorationsCollection();
  let authorEpoch = 0;
  const pendingAuthors = new Map<string, ReturnType<typeof setTimeout>>();

  function clearPendingAuthors(): void {
    for (const timer of pendingAuthors.values()) clearTimeout(timer);
    pendingAuthors.clear();
  }

  function displayLine(value: string | null, emptyLabel: string): string {
    return value == null ? `(${emptyLabel})` : value;
  }

  function setSelection(entry: LocalSelection, include: boolean): void {
    if (!state.ready || state.documentView !== 'shared') {
      showToast(uiText('Переключитесь на совместную версию и дождитесь подключения.'), true);
      return;
    }
    send({
      type: 'personalFileSelectionSet',
      path: state.path,
      changeId: entry.id,
      include: include ? 1 : 0,
      revision: state.documentVariants?.localSelectionRevision ?? '',
    });
  }

  function renderSelections(renderDialog = dialog.open): void {
    const entries = state.documentVariants?.localSelections ?? [];
    const blocked = uiMessage(state.documentVariants?.localSelectionBlocked ?? '');
    const disabled = Boolean(state.documentVariants?.gitConflicts.length);
    if (renderDialog) {
      selectionsElement.replaceChildren();
      if (blocked && entries.length) {
        const warning = document.createElement('div');
        warning.className = 'personal-selection-empty';
        warning.textContent = blocked;
        selectionsElement.append(warning);
      }
      if (!entries.length) {
        const empty = document.createElement('div');
        empty.className = 'personal-selection-empty';
        empty.textContent = blocked || uiText('Совместная версия не отличается от Git HEAD.');
        selectionsElement.append(empty);
      }
      for (const entry of entries) {
        const row = document.createElement('label');
        row.className = `personal-selection-row ${entry.state}`;
        const checkbox = document.createElement('input');
        checkbox.type = 'checkbox';
        checkbox.checked = entry.state === 'included';
        checkbox.indeterminate = entry.state === 'custom';
        checkbox.disabled = disabled;
        checkbox.addEventListener('change', () => setSelection(entry, checkbox.checked));
        const label = document.createElement('span');
        label.className = 'personal-selection-label';
        label.textContent =
          entry.kind === 'local-only' && entry.gitLine === null
            ? entry.label + uiText(' · только в личной версии')
            : entry.kind === 'structure'
              ? uiMessage(entry.label)
              : uiText(
                  '{0} · строка {1}{2}',
                  entry.label,
                  entry.lineNumber,
                  entry.kind === 'local-only' ? uiText(' · только в личной версии') : '',
                );
        const diff = document.createElement('span');
        diff.className = 'personal-selection-diff';
        const before = document.createElement('del');
        before.textContent =
          entry.kind === 'local-only'
            ? displayLine(entry.localLine ?? null, uiText('в личной версии строки нет'))
            : displayLine(entry.gitLine, uiText('в Git строки нет'));
        const after = document.createElement('ins');
        after.textContent =
          entry.kind === 'structure'
            ? uiText('Изменена структура, отдельные комментарии или порядок строк')
            : entry.kind === 'local-only'
              ? displayLine(entry.gitLine, uiText('в Git строки нет'))
              : displayLine(entry.sharedLine, uiText('удалено в совместной версии'));
        diff.append(before, after);
        row.append(checkbox, label, diff);
        selectionsElement.append(row);
      }
    }

    const included = entries.filter((entry) => entry.state === 'included').length;
    const custom = entries.filter((entry) => entry.state === 'custom').length;
    notice.hidden = included === 0;
    notice.textContent = included
      ? uiText('В локальный файл включено изменений из совместной версии: {0}.', included)
      : '';
    openButton.classList.toggle('has-included', included > 0);
    openButton.textContent = included ? uiText('Локальный файл · {0}', included) : uiText('Локальный файл');
    const decorations =
      state.documentView === 'shared' && !disabled
        ? entries
            .filter((entry) => entry.kind !== 'structure')
            .map((entry) => ({
              range: new monaco.Range(entry.lineNumber, 1, entry.lineNumber, 1),
              options: {
                // Keep the glyph anchored to column 1 of the model line. A whole-line
                // decoration is repeated by Monaco for every visual word-wrap row.
                isWholeLine: false,
                glyphMarginClassName: `local-file-check ${entry.state}`,
                glyphMarginHoverMessage: {
                  value:
                    entry.state === 'included'
                      ? uiText('Изменение включено в локальный файл. Нажмите, чтобы вернуть Git-вариант.')
                      : entry.state === 'excluded'
                        ? uiText('В локальном файле оставлен Git-вариант. Нажмите, чтобы включить совместный.')
                        : uiText(
                            'Локальный вариант отличается и от Git, и от совместного. Нажмите, чтобы включить совместный.',
                          ),
                },
              },
            }))
        : [];
    selectionDecorations.set(decorations);
    if (custom) openButton.title = uiText('Собственных или устаревших локальных вариантов: {0}', custom);
    else openButton.removeAttribute('title');
  }

  function renderConflicts(force = false): void {
    if (!force && !dialog.open) return;
    conflictsElement.replaceChildren();
    for (const conflict of state.documentVariants?.gitConflicts ?? []) {
      const wholeFile = conflict.key === '__duplicate_keys__';
      const row = document.createElement('section');
      const label = document.createElement('h3');
      label.textContent =
        wholeFile || conflict.key === '__file_structure__' ? uiMessage(conflict.label) : conflict.label;
      const detail = document.createElement('pre');
      detail.textContent = wholeFile
        ? uiText(
            'Выбор относится ко всему файлу. Личная версия может содержать устаревшие строки. Сохраните её копию перед выбором.',
          )
        : conflict.reason === 'legacy-base-unknown'
          ? uiText('У сохранённой версии нет надёжной базы Git. Проверьте версии «Моя» и «Git» перед выбором.')
          : uiText(
              'База: {0}\nМоя: {1}\nGit: {2}',
              conflict.baseLine ?? uiText('(структура или удаление)'),
              conflict.collaborativeLine ?? uiText('(структура или удаление)'),
              conflict.externalLine ?? uiText('(структура или удаление)'),
            );
      row.append(label, detail);
      if (wholeFile) {
        const copy = document.createElement('button');
        const status = document.createElement('div');
        status.setAttribute('role', 'status');
        copy.type = 'button';
        copy.textContent = uiText('Скопировать личную версию');
        copy.addEventListener('click', async () => {
          if (!state.documentVariants) return;
          try {
            await copyTextToClipboard(state.documentVariants.mine);
            status.textContent = uiText('Личная версия скопирована. Вставьте её в отдельный файл.');
          } catch {
            status.textContent = uiText('Не удалось скопировать личную версию.');
          }
        });
        row.append(status, copy);
      }
      for (const [choice, title] of [
        ['mine', wholeFile ? uiText('Оставить весь личный файл') : uiText('Оставить мою правку')],
        ['git', wholeFile ? uiText('Взять весь файл из Git') : uiText('Взять Git')],
      ] as const) {
        const button = document.createElement('button');
        button.type = 'button';
        button.textContent = title;
        button.addEventListener('click', async () => {
          if (
            wholeFile &&
            !(await confirmAction(
              button,
              choice === 'git'
                ? uiText('Заменить всю личную версию содержимым Git? Все личные правки в этом файле будут сброшены.')
                : uiText(
                    'Оставить личную версию целиком? Это может вернуть в рабочий файл старые строки и отменить новые изменения Git.',
                  ),
              { label: title, danger: true },
            ))
          )
            return;
          send({
            type: 'personalConflictResolve',
            path: state.path,
            key: conflict.key,
            choice,
            conflictId: conflict.id,
          });
          for (const control of row.querySelectorAll<HTMLButtonElement>('button')) control.disabled = true;
        });
        row.append(button);
      }
      conflictsElement.append(row);
    }
  }

  function openDialog(): void {
    renderSelections(true);
    renderConflicts(true);
    dialog.showModal();
  }

  const gutterClick = editor.onMouseDown((event) => {
    if (event.target.type !== monaco.editor.MouseTargetType.GUTTER_GLYPH_MARGIN) return;
    if (!event.target.element?.classList?.contains('local-file-check')) return;
    const lineNumber = event.target.position?.lineNumber;
    const entries = (state.documentVariants?.localSelections ?? []).filter((entry) => entry.lineNumber === lineNumber);
    if (entries.length === 1) setSelection(entries[0], entries[0].state !== 'included');
    else if (entries.length > 1) openDialog();
  });

  function applyText(text: string): boolean {
    if (editor.getValue() === text) return false;
    const model = editor.getModel();
    if (!model) return false;
    beforeChange();
    state.applyingRemote = true;
    try {
      model.setValue(text);
    } finally {
      state.applyingRemote = false;
    }
    afterChange();
    onChanged();
    return true;
  }

  function textFor(view: string): string {
    const variants = state.documentVariants;
    if (!variants) return editor.getValue();
    if (view === 'git') return variants.git;
    if (view === 'mine') return variants.mine;
    if (view.startsWith('author:')) return variants.authors.get(view.slice(7)) ?? variants.shared;
    return variants.shared;
  }

  function select(view: string): void {
    const valid = ['shared', 'mine', 'git'].includes(view) || view.startsWith('author:');
    state.documentView = valid ? view : 'shared';
    selector.value = state.documentView;
    if (state.documentView.startsWith('author:') && !state.documentVariants?.authors.has(state.documentView.slice(7))) {
      const authorId = state.documentView.slice(7);
      if (!pendingAuthors.has(authorId)) {
        const epoch = authorEpoch;
        const timer = setTimeout(() => {
          pendingAuthors.delete(authorId);
          if (
            authorEpoch === epoch &&
            state.documentView === `author:${authorId}` &&
            !state.documentVariants?.authors.has(authorId)
          )
            select(state.documentView);
        }, 10_000);
        pendingAuthors.set(authorId, timer);
        send({ type: 'documentVariantRequest', path: state.path, authorId, variantEpoch: String(authorEpoch) });
        showToast(uiText('Загружается персональная версия участника…'));
      }
      return;
    }
    applyText(textFor(state.documentView));
    editor.updateOptions({
      readOnly:
        !state.ready ||
        !canEditDocument(state, state.relativePath ?? '') ||
        state.documentView !== 'shared' ||
        ['applied', 'closed'].includes(state.ticket?.status ?? ''),
    });
    showToast(
      state.documentView === 'shared'
        ? uiText('Открыта совместная версия.')
        : state.documentView === 'mine'
          ? uiText('Предпросмотр Git + только ваши изменения.')
          : state.documentView === 'git'
            ? uiText('Предпросмотр чистого Git HEAD.')
            : uiText('Предпросмотр изменений: {0}.', selector.selectedOptions[0]?.textContent ?? uiText('участник')),
    );
    renderSelections();
  }

  selector.addEventListener('change', () => select(selector.value));
  openButton.addEventListener('click', openDialog);
  const gitButton = requiredElement<HTMLButtonElement>('#personal-file-git');
  gitButton.addEventListener('click', async () => {
    if (
      !(await confirmAction(gitButton, uiText('Записать в рабочий файл чистую версию Git HEAD?'), {
        label: uiText('Записать'),
      }))
    )
      return;
    send({ type: 'personalFileMaterialize', path: state.path, mode: 'git' });
    dialog.close();
  });
  requiredElement<HTMLButtonElement>('#personal-file-mine').addEventListener('click', () => {
    send({ type: 'personalFileMaterialize', path: state.path, mode: 'mine' });
    dialog.close();
  });

  function update(payload: DocumentVariantsPayload): void {
    const previous = state.documentVariants;
    const texts = variantTexts(previous, payload, state.reviewDocument?.text());
    if (texts.minePatchMissed) {
      send({ type: 'documentVariantsRequest', path: state.path });
      return;
    }
    const authors = retainedAuthorPreviews(previous, texts);
    const authorBaseChanged = authors !== previous?.authors;
    if (authorBaseChanged) {
      authorEpoch += 1;
      clearPendingAuthors();
    }
    state.documentVariants = {
      ...texts,
      contributors: payload.contributors ?? [],
      conflicts: payload.conflicts ?? [],
      gitConflicts: payload.gitConflicts ?? [],
      localSelections: payload.localSelections ?? [],
      localSelectionBlocked: payload.localSelectionBlocked ?? '',
      localSelectionRevision: payload.localSelectionRevision ?? '',
      authors,
    };
    for (const option of [...selector.querySelectorAll<HTMLOptionElement>('[data-author]')]) option.remove();
    for (const contributor of state.documentVariants.contributors) {
      const option = document.createElement('option');
      option.value = `author:${contributor.id}`;
      option.dataset.author = contributor.id;
      option.textContent = uiText('Изменения: {0}', contributor.displayName);
      selector.append(option);
    }
    selector.value = state.documentView;
    if (state.documentView.startsWith('author:')) select(state.documentView);
    else if (state.documentView !== 'shared') applyText(textFor(state.documentView));
    selector.disabled = false;
    const conflictCount = state.documentVariants.conflicts.length;
    const gitConflicts = state.documentVariants.gitConflicts;
    requiredElement<HTMLButtonElement>('#personal-file-mine').disabled = gitConflicts.length > 0;
    renderConflicts();
    openButton.disabled = false;
    message.textContent = gitConflicts.length
      ? uiText(
          'Запись личной версии приостановлена: конфликтов с Git – {0}. Выберите вариант для каждого конфликта.',
          gitConflicts.length,
        )
      : conflictCount
        ? uiText(
            'Ваши персональные изменения пересекаются с вариантами других участников. Конфликтующих ключей: {0}.',
            conflictCount,
          )
        : uiText('Рабочий файл содержит только Git и ваши изменения; совместная версия хранится отдельно.');
    dialog.classList.toggle('has-conflicts', conflictCount > 0 || gitConflicts.length > 0);
    openButton.classList.toggle('has-conflicts', conflictCount > 0 || gitConflicts.length > 0);
    renderSelections();
  }

  function updateAuthor(payload: { variantEpoch: string; authorId: string; textBase64: string }): void {
    if (!state.documentVariants) return;
    if (payload.variantEpoch !== String(authorEpoch)) return;
    const pending = pendingAuthors.get(payload.authorId);
    if (pending) clearTimeout(pending);
    pendingAuthors.delete(payload.authorId);
    state.documentVariants.authors.set(payload.authorId, decodeBase64(payload.textBase64));
    if (state.documentView === `author:${payload.authorId}`) select(state.documentView);
  }

  function status(payload: { message: string }): void {
    message.textContent = uiMessage(payload.message);
    openButton.disabled = false;
    showToast(uiMessage(payload.message));
  }

  return {
    update,
    updateAuthor,
    status,
    select,
    dispose() {
      clearPendingAuthors();
      gutterClick.dispose();
      selectionDecorations.clear();
    },
  };
}
