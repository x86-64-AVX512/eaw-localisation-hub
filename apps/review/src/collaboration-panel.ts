import { uiText } from '../../../packages/shared/src/ui-language.mts';
import { byteToUtf16, utf16ToByte } from './review-utilities.ts';
import { listButton } from './list-items.ts';
import { createReservationList } from './reservation-list.ts';
import { createReservationEditor } from './reservation-editor.ts';
import { requiredElement } from './dom-elements.ts';
import type { CollaborationPanelOptions, ReviewExternalConflict } from './review-state.ts';

export function createCollaborationPanel({
  state,
  editor,
  send,
  selectionBytes,
  jumpToBytes,
  showToast,
  openConflictDiff,
  canEditReservations = () => true,
  anchor,
}: CollaborationPanelOptions) {
  const reservationEditor = createReservationEditor({
    state,
    editor,
    send,
    selectionBytes,
    jumpToBytes,
    showToast,
    canEditReservations,
    anchor,
  });
  const presenceList = requiredElement<HTMLElement>('#presence-list');
  const presenceCount = requiredElement<HTMLElement>('#presence-count');
  const reservationTarget = requiredElement<HTMLSelectElement>('#reservation-target');
  const reservationComment = requiredElement<HTMLInputElement>('#reservation-comment');
  const conflictSection = requiredElement<HTMLElement>('.conflicts-section');
  const conflictList = requiredElement<HTMLElement>('#conflict-list');
  const conflictCount = requiredElement<HTMLElement>('#conflict-count');
  const deleteReservation = requiredElement<HTMLButtonElement>('#reservation-delete');
  const renderReservations = createReservationList({
    state,
    jumpToBytes,
    showToast,
    deleteReservation,
    canEditReservations,
    onSelect: reservationEditor.refresh,
  });
  const keepCollaborative = requiredElement<HTMLButtonElement>('#conflict-collaborative');
  const useExternal = requiredElement<HTMLButtonElement>('#conflict-external');
  function jumpToConflict(conflict: ReviewExternalConflict): void {
    const model = editor.getModel();
    if (!conflict || conflict.key.startsWith('__')) {
      editor.setPosition({ lineNumber: 1, column: 1 });
      editor.revealLineInCenter(1);
    } else {
      const line =
        model?.getLinesContent().findIndex((value) => value.trimStart().startsWith(`${conflict.key}:`)) ?? -1;
      if (line >= 0) {
        editor.setPosition({ lineNumber: line + 1, column: 1 });
        editor.revealLineInCenter(line + 1);
      }
    }
    editor.focus();
  }

  function renderPresences() {
    presenceList.replaceChildren();
    presenceList.append(
      listButton(
        uiText('{0} (вы)', state.user),
        uiText('Текущий Review-клиент'),
        state.color,
        false,
        () => editor.focus(),
        state.avatarBase64,
      ),
    );
    const values = [...state.presences.values()].sort((left, right) => left.user.localeCompare(right.user, 'ru'));
    for (const presence of values) {
      let line = uiText('позиция обновляется');
      try {
        const model = editor.getModel();
        if (!model) throw new Error(uiText('Редактор ещё не открыл документ.'));
        const position = model.getPositionAt(byteToUtf16(editor.getValue(), presence.positionByte));
        line = uiText('строка {0}', position.lineNumber);
      } catch {
        /* A following presence update will supply positions for the new text. */
      }
      presenceList.append(
        listButton(
          presence.user,
          line,
          presence.color,
          false,
          () => {
            try {
              jumpToBytes(presence.positionByte, presence.anchorByte);
            } catch {
              showToast(uiText('Позиция участника обновляется.'), true);
            }
          },
          presence.avatarBase64,
        ),
      );
    }
    presenceCount.textContent = String(values.length + 1);
  }

  function renderTargets() {
    const previous = reservationTarget.value;
    reservationTarget.replaceChildren();
    if (state.reservationTargetsLoaded === false) {
      const placeholder = document.createElement('option');
      placeholder.textContent = uiText('Загрузка участников…');
      placeholder.disabled = true;
      placeholder.selected = true;
      reservationTarget.append(placeholder);
      return;
    }
    state.reservationTargets.forEach((target, index) => {
      const option = document.createElement('option');
      option.value = String(index);
      option.textContent = `${target.displayName}${target.isSelf ? uiText(' (вы)') : ''}`;
      reservationTarget.append(option);
    });
    if ([...reservationTarget.options].some((option) => option.value === previous)) reservationTarget.value = previous;
  }

  function renderConflicts() {
    const previousScrollTop = conflictList.scrollTop;
    conflictList.replaceChildren();
    const values = [...state.externalConflicts.values()];
    conflictSection.hidden = values.length === 0;
    for (const item of values) {
      const identity = `${item.source || 'disk'}:${item.key}`;
      conflictList.append(
        listButton(item.label, item.detail ?? '', '#ff9b57', state.selectedConflict === identity, () => {
          state.selectedConflict = identity;
          keepCollaborative.disabled = false;
          useExternal.disabled = false;
          renderConflicts();
          jumpToConflict(item);
          openConflictDiff?.(item);
        }),
      );
    }
    conflictCount.textContent = String(values.length);
    if (!state.externalConflicts.has(state.selectedConflict)) {
      state.selectedConflict = '';
      keepCollaborative.disabled = true;
      useExternal.disabled = true;
    }
    conflictList.scrollTop = previousScrollTop;
  }

  function refresh(sections: Set<string> | null = null): void {
    if (!sections || sections.has('presences')) renderPresences();
    if (!sections || sections.has('targets')) renderTargets();
    if (!sections || sections.has('reservations')) renderReservations();
    if (!sections || sections.has('conflicts')) renderConflicts();
    reservationEditor.refresh();
  }

  requiredElement<HTMLButtonElement>('#reservation-create').addEventListener('click', () => {
    if (!canEditReservations()) return;
    const range = selectionBytes();
    if (range.start === range.end) return showToast(uiText('Сначала выделите один или несколько ключей.'), true);
    const target = state.reservationTargets[Number(reservationTarget.value)];
    if (!target) return showToast(uiText('Не удалось определить владельца брони.'), true);
    send({
      type: 'reservationCreate',
      path: state.path,
      startByte: range.start,
      endByte: range.end,
      assigneeId: target.id,
      assignee: target.displayName,
      assigneeColor: target.color,
      comment: reservationComment.value.trim(),
    });
  });
  requiredElement<HTMLButtonElement>('#reservation-delete-at').addEventListener('click', () => {
    if (!canEditReservations()) return;
    const selection = editor.getSelection();
    const model = editor.getModel();
    if (!selection || !model) return;
    const offset = model.getOffsetAt(selection.getPosition());
    send({ type: 'reservationDeleteAt', path: state.path, positionByte: utf16ToByte(editor.getValue(), offset) });
  });
  deleteReservation.addEventListener('click', () => {
    if (canEditReservations() && state.selectedReservation && renderReservations.selectedVisible()) {
      send({ type: 'reservationDelete', path: state.path, id: state.selectedReservation });
    }
  });
  function resolveConflict(choice: 'collaborative' | 'external'): void {
    const conflict = state.externalConflicts.get(state.selectedConflict);
    if (conflict)
      send({
        type: 'externalConflictResolve',
        path: state.path,
        key: conflict.key,
        source: conflict.source || 'disk',
        conflictId: conflict.conflictId,
        choice,
      });
  }
  keepCollaborative.addEventListener('click', () => resolveConflict('collaborative'));
  useExternal.addEventListener('click', () => resolveConflict('external'));

  return {
    refresh,
    receiveReservationUpdate: reservationEditor.receive,
    hasDraft: reservationEditor.hasDraft,
    dispose: reservationEditor.dispose,
  };
}
