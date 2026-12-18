import { createDiscussionEditor } from './discussion-editor.ts';
import { readLaunchToken } from './launch-session.ts';
import { uiText, uiMessage } from '../../../packages/shared/src/ui-language.mts';
import { createTextStatisticsAction } from './text-statistics.ts';
import { createSuggestionContextMenu } from './suggestion-context-menu.ts';
import { createThemedSelects } from './themed-select.ts';
import { createWorkspaceRuntime, isWorkspaceVisible } from './workspace-runtime.ts';
import { createDocumentCloser } from './document-close.ts';
import * as monaco from 'monaco-editor';
import './style.css';
import { initialiseUiLanguage, createLanguageSelector } from './ui-language.ts';
import { canEditDocument } from '../../../packages/shared/src/document-permissions.mts';
import { applyDocumentPermissions } from './document-permissions.ts';
import { applyAgentIdentity } from './agent-identity.ts';
import { loadReviewDashFont, reviewFontFamily } from './editor-font.ts';
import { createAvatarProfile } from './avatar-profile.ts';
import { createCollaborationPanel } from './collaboration-panel.ts';
import { createDecorationRenderer } from './editor-decorations.ts';
import { acceptDocumentReady, applyDocumentStatus } from './document-status.ts';
import { createEditingModeController } from './editing-mode.ts';
import { createEditorCoordinates } from './editor-coordinates.ts';
import { createEnglishOriginal } from './english-original.ts';
import { createGitHistoryPanel, createHistoryPanel } from './history-panel.ts';
import { createKeyReplacementPanel } from './key-replacement-panel.ts';
import { createAiLocalisationPanel } from './ai-localisation-panel.ts';
import { createPresenceController } from './presence-controller.ts';
import { createReviewCards } from './review-cards.ts';
import { createReviewNavigation } from './review-navigation.ts';
import { createCollaborationRefresh, createReviewRefresh } from './review-refresh.ts';
import { createRecoveryBanner } from './recovery-banner.ts';
import { createTicketPanel } from './ticket-panel.ts';
import { createDeletedBranchesPanel } from './deleted-branches-panel.ts';
import { createScrollSync } from './scroll-sync.ts';
import { createSyntaxDiagnostics } from './syntax-diagnostics.ts';
import { configureReadOnlyReview, reportReadOnlyOpen } from './read-only-review.ts';
import { createAgentConnection } from './agent-connection.ts';
import { createGitConflictDiff } from './git-conflict-diff.ts';
import { applyCollaborationMessage } from './collaboration-messages.ts';
import { createDocumentVariants } from './document-variants.ts';
import { createRemoteDocument } from './remote-document.ts';
import { createLocalisationAuditPanel } from './localisation-audit-panel.ts';
import { createHelpPanel } from './help-panel.ts';
import { createNotificationCenter } from './notification-center.ts';
import { requiredButton, requiredElement } from './dom-elements.ts';
import { createAppState, resetWorkspaceCollaboration } from './app-state.ts';
import { createCommentActions } from './comment-actions.ts';
import { createRepositorySyncPanel } from './repository-sync-panel.ts';
import { parseAgentMessage } from './agent-message.ts';
import type { BootstrapPayload } from './app-state.ts';
import { createAppbarLayout } from './appbar-layout.ts';
import { createEditorSettings } from './editor-settings.ts';
import { createSpellcheck } from './spellcheck.ts';
import { createWorkspaceTabs } from './workspace-tabs.ts';
import { createDialogController, decodeBase64, encodeBase64 } from './review-utilities.ts';
(self as typeof self & { MonacoEnvironment?: { getWorker: () => Worker } }).MonacoEnvironment = {
  getWorker: () => new Worker('/editor.worker.js', { type: 'module' }),
};
const hash = new URLSearchParams(location.hash.slice(1)),
  token = readLaunchToken(hash);
const languageSettings = await initialiseUiLanguage(token);
const themedSelects = createThemedSelects();
const requestedPath = hash.get('path') ?? '',
  requestedTicket = hash.get('ticket') ?? '',
  readOnlyMode = hash.get('readOnly') ?? hash.get('readonly') ?? '',
  requestedPair = hash.get('pair') ?? '',
  requestedCommit = hash.get('commit') ?? '',
  requestedLine = Number(hash.get('line') ?? 0);
const state = createAppState(),
  statusElement = requiredElement('#status'),
  toastElement = requiredElement('#toast');
const appbarLayout = createAppbarLayout(requiredElement('.appbar'));
const askText = createDialogController();
let toastTimer: ReturnType<typeof setTimeout> | undefined;
function setStatus(text: string, error = false): void {
  statusElement.textContent = text;
  statusElement.classList.toggle('error', error);
}
function showToast(text: string, error = false): void {
  clearTimeout(toastTimer);
  toastElement.textContent = uiMessage(text);
  toastElement.classList.toggle('error', error);
  toastElement.classList.add('visible');
  toastTimer = setTimeout(() => toastElement.classList.remove('visible'), 4200);
}
const workspaceTabs = createWorkspaceTabs({ token, requestedPath, requestedTicket, readOnlyMode, showToast });
monaco.languages.register({ id: 'eaw-yaml' });
monaco.languages.setMonarchTokensProvider('eaw-yaml', {
  tokenizer: {
    root: [
      [/^\s*l_[a-z_]+:/, 'keyword'],
      [/^\s*[^#\s][^:]*?(?=:(?:\d+)?\s)/, 'type.identifier'],
      [/:\d+/, 'number'],
      [/"(?:[^"\\]|\\.)*"/, 'string'],
      [/#.*$/, 'comment'],
    ],
  },
});
await loadReviewDashFont();
const editor = monaco.editor.create(requiredElement('#editor'), {
  value: '',
  language: 'eaw-yaml',
  theme: 'vs-dark',
  automaticLayout: true,
  readOnly: true,
  fontFamily: reviewFontFamily(),
  fontSize: 15,
  lineHeight: 23,
  minimap: { enabled: false },
  wordWrap: 'on',
  wrappingStrategy: 'advanced',
  glyphMargin: true,
  padding: { top: 12, bottom: 40 },
  scrollBeyondLastLine: false,
  renderWhitespace: 'selection',
  roundedSelection: false,
  unicodeHighlight: { ambiguousCharacters: false, invisibleCharacters: true },
});
let agentConnection: ReturnType<typeof createAgentConnection> | undefined;
appbarLayout.connectEditor(editor);
createEditorSettings({ monaco, editor, showToast });
const spellcheck = createSpellcheck({ monaco, editor, token, showToast });
const syntaxDiagnostics = createSyntaxDiagnostics({
  monaco,
  editor,
  token,
  showToast,
  getFilePath: () => state.relativePath,
});
const anchor = <T extends { type: string }>(message: T): T => state.reviewDocument?.anchor(message) ?? message;
function send(message: { type: string; [field: string]: unknown }): boolean {
  if (!isWorkspaceVisible() && ['activate', 'cursor'].includes(message.type)) return false;
  return agentConnection?.send(message.reviewAnchors ? message : anchor(message)) ?? false;
}
const { rangeFromBytes, selectionBytes, jumpToBytes, positionByteAt } = createEditorCoordinates({
  monaco,
  state,
  editor,
});
let editingMode!: ReturnType<typeof createEditingModeController>;
let reviewCards!: ReturnType<typeof createReviewCards>;
const discussionEditor = createDiscussionEditor({
  state,
  editor,
  rangeFromBytes,
  send,
  showToast,
  refresh: () => reviewCards?.render(),
});
reviewCards = createReviewCards({
  state,
  editor,
  rangeFromBytes,
  send,
  discussionEditor,
  showToast,
  onEditSuggestion: (item) => editingMode?.editSuggestion(item),
  onAcceptSuggestion: (item) => editingMode?.acceptSuggestion(item),
  onRevertSuggestion: (item) => editingMode?.revertSuggestion(item),
});
const gitConflictDiff = createGitConflictDiff({ monaco, state, send });
const collaborationPanel = createCollaborationPanel({
  state,
  editor,
  send,
  selectionBytes,
  jumpToBytes,
  showToast,
  openConflictDiff: gitConflictDiff.open,
  anchor,
  canEditReservations: () =>
    state.ready && state.documentView === 'shared' && !editor.getOption(monaco.editor.EditorOption.readOnly),
});
const refreshDecorations = createDecorationRenderer({
  monaco,
  state,
  editor,
  rangeFromBytes,
  onLayout: () => {
    reviewCards.layout();
    appbarLayout.updatePosition();
  },
});
const reviewRefresh = createReviewRefresh(() => {
  refreshDecorations();
  reviewCards.render();
});
const presenceController = createPresenceController({ state, editor, send });
editingMode = createEditingModeController({
  state,
  editor,
  send,
  showToast,
  onDraftStateChange: reviewRefresh.schedule,
});
const avatarProfile = createAvatarProfile({ state, send, showToast });
const recoveryBanner = createRecoveryBanner({ state, send, showToast });
const closeActiveDocument = createDocumentCloser({
  state,
  editingMode,
  refresh: () => collaborationRefresh.refreshAll(),
  connection: () => agentConnection,
});
createLanguageSelector(token, languageSettings, closeActiveDocument, showToast);
const ticketPanel = createTicketPanel({
  monaco,
  state,
  editor,
  token,
  requestedPath,
  showToast,
  beforeNavigate: closeActiveDocument,
});
const deletedBranchesPanel = createDeletedBranchesPanel({ monaco, token, showToast });
const keyReplacementPanel = createKeyReplacementPanel({ state, token, showToast });
const localisationAuditPanel = createLocalisationAuditPanel({ monaco, state, token, showToast });
const aiLocalisationPanel = createAiLocalisationPanel({ monaco, editor, state, token, showToast });
const helpPanel = createHelpPanel({ state, token, showToast });
const notificationCenter = createNotificationCenter({ token, showToast });
const repositorySyncPanel = createRepositorySyncPanel({ token, showToast });
const scrollSync = createScrollSync({ editor, initialPair: requestedPair });
createEnglishOriginal({ state, editor, token, showToast, onOpened: (pair) => scrollSync.setPair(pair) });
const historyPanel = createHistoryPanel({ monaco, state, editor, send, showToast });
const gitHistoryPanel = createGitHistoryPanel({ monaco, state, token, showToast });
const documentVariants = createDocumentVariants({
  monaco,
  state,
  editor,
  send,
  showToast,
  beforeChange: () => editingMode.beforeRemoteChange(),
  afterChange: () => editingMode.afterRemoteChange(),
  onChanged: () => {
    reviewRefresh.schedule();
    collaborationPanel.refresh();
  },
});
const collaborationRefresh = createCollaborationRefresh(refreshDecorations, collaborationPanel);
const applyRemoteReplace = createRemoteDocument({
  state,
  editor,
  editingMode,
  send,
  onChanged: () => {
    reviewRefresh.schedule();
    collaborationPanel.refresh();
  },
});
function handleMessage(raw: unknown): void {
  const message = parseAgentMessage(raw);
  if (!message) return;
  if (message.type === 'ticketCatalogChanged') {
    ticketPanel.refresh(message.revision);
    return;
  }
  if (message.type === 'ticketUnavailable' && message.ticketId === state.ticket?.id) {
    ticketPanel.leaveUnavailable(message.reason);
    return;
  }
  if (message.path && message.path.toLowerCase() !== state.path.toLowerCase()) return;
  if (message.type === 'discussionResult') {
    discussionEditor.receive(message);
    return;
  }
  if (reviewRefresh.handleBatch(message.type)) return;
  if (applyCollaborationMessage(state, message, collaborationPanel.receiveReservationUpdate)) {
    scheduleRefresh(message.type);
    return;
  }
  if (message.type === 'agentHello') {
    reviewRefresh.reset();
    applyAgentIdentity(state, message);
    setStatus(`${message.user} · ${message.workspace}`);
    collaborationPanel.refresh();
    discussionEditor.refresh();
    avatarProfile.refresh();
    recoveryBanner.refresh();
    helpPanel.refresh();
    applyDocumentPermissions(state, editor);
    reviewRefresh.schedule();
    commentActions.refresh();
  } else if (message.type === 'documentStatus') {
    applyDocumentStatus(message, state, editor, setStatus);
    refreshWriteControls();
  } else if (message.type === 'documentReady') {
    if (!acceptDocumentReady(message, state)) return;
    activateReadView();
    spellcheck.start();
    state.reviewDocument?.replay();
    ticketPanel.refresh();
    editor.updateOptions({
      readOnly:
        !canEditDocument(state, state.relativePath) ||
        state.documentView !== 'shared' ||
        ['applied', 'closed'].includes(state.ticket?.status ?? ''),
    });
    setStatus(uiText('Совместный документ подключён'));
    refreshWriteControls();
    workspaceRuntime.ready();
  } else if (message.type === 'documentSync') {
    state.reviewDocument?.receive(message);
    activateReadView();
  } else if (message.type === 'replace') applyRemoteReplace(message);
  else if (message.type === 'documentVariants') documentVariants.update(message);
  else if (message.type === 'documentVariant') documentVariants.updateAuthor(message);
  else if (message.type === 'personalFileStatus') documentVariants.status(message);
  else if (message.type === 'notice') showToast(uiMessage(message.message));
  else if (message.type === 'history') historyPanel.update(message.entries ?? [], message.headId ?? '');
  else if (message.type === 'historyVersion') historyPanel.receiveVersion(message);
  else if (message.type === 'recoveryCode') recoveryBanner.receive(message.recoveryCode);
  else if (message.type === 'workspaceChanged') {
    state.workspace = message.workspace || state.workspace;
    const ready = message.phase === 'ready';
    if (!state.ticket) requiredElement('#document-name').textContent = `${state.relativePath} · ${state.workspace}`;
    if (!ready) {
      state.ready = false;
      editor.updateOptions({ readOnly: true });
      resetWorkspaceCollaboration(state);
      refreshWriteControls();
    }
    setStatus(uiMessage(message.message), !ready);
    showToast(uiMessage(message.message), !ready);
  } else if (message.type === 'error') {
    recoveryBanner.handleError(message.message);
    setStatus(uiMessage(message.message), true);
    showToast(uiMessage(message.message), true);
  }
  scheduleRefresh(message.type);
}
function activateReadView(): void {
  if (state.viewReady) return;
  send({ type: 'activate', path: state.path, positionByte: 0, anchorByte: 0 });
  state.viewReady = true;
  workspaceRuntime.ready();
  presenceController.publish();
}

function refreshWriteControls(): void {
  applyDocumentPermissions(state, editor);
  collaborationPanel.refresh();
  discussionEditor.refresh();
  commentActions.refresh();
  reviewRefresh.schedule();
}

function scheduleRefresh(type: string): void {
  if (/^(presence|reservation|externalConflict)/.test(type)) collaborationRefresh.schedule(type);
  if (/^(comment|suggestion)/.test(type)) reviewRefresh.schedule();
}
function collaborativeUndo() {
  if (state.ready) editingMode.undo();
}
function collaborativeRedo() {
  if (state.ready) editingMode.redo();
}
requiredButton('#undo').addEventListener('click', collaborativeUndo);
requiredButton('#redo').addEventListener('click', collaborativeRedo);
editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyZ, collaborativeUndo);
editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyY, collaborativeRedo);
editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyMod.Shift | monaco.KeyCode.KeyZ, collaborativeRedo);
editor.addCommand(monaco.KeyCode.Enter, () => state.ready && editingMode.insertLineBreak());
const reviewNavigation = createReviewNavigation({
  state,
  editor,
  positionByteAt,
  focusCard: reviewCards.focusCard,
  finishSuggestionAt: editingMode.finishSuggestionAt,
  onSuggestion: (suggestion) => {
    const own = suggestion.authorId ? suggestion.authorId === state.userId : suggestion.author === state.user;
    if (state.editingSuggestionId || !editingMode.isSuggesting() || !own) return;
    const item = state.suggestions.get(suggestion.id);
    if (item) editingMode.editSuggestion(item);
  },
});
editor.onDidScrollChange(reviewCards.syncScroll);
requiredElement('#review-lane').addEventListener('scroll', reviewCards.layout);
window.addEventListener('resize', reviewCards.layout);
const commentActions = createCommentActions({
  monaco,
  editor,
  state,
  button: requiredButton('#comment-create'),
  selectionBytes,
  openDraft: discussionEditor.create,
  showToast,
  anchor,
});
const textStatistics = createTextStatisticsAction({ editor, showToast });
const suggestionContextMenu = createSuggestionContextMenu(editor);
const hasDraft = () =>
  editingMode.hasDraft() || collaborationPanel.hasDraft() || discussionEditor.hasDraft() || recoveryBanner.hasDraft();
const workspaceRuntime = createWorkspaceRuntime({
  state,
  editor,
  hasDraft,
  send,
  close: closeActiveDocument,
  onVisible: () => {
    presenceController.publish();
    syntaxDiagnostics.refresh();
    reviewRefresh.schedule();
  },
});
async function start() {
  if (readOnlyMode) {
    agentConnection = createAgentConnection({
      token,
      multiplex: true,
      onMessage() {},
      onOpen() {},
      onWaiting() {},
    });
  }
  if (!token || !requestedPath) throw new Error(uiText('Review-приложение запущено без локальной сессии или файла.'));
  const bootstrapQuery = new URLSearchParams({ path: requestedPath });
  if (hash.has('session')) bootstrapQuery.set('workspace', '1');
  if (requestedTicket) bootstrapQuery.set('ticket', requestedTicket);
  if (readOnlyMode) bootstrapQuery.set('readonly', readOnlyMode);
  if (requestedCommit) bootstrapQuery.set('commit', requestedCommit);
  const bootstrap = await fetch(`/api/bootstrap?${bootstrapQuery}`, {
    headers: { Authorization: `Bearer ${token}` },
    cache: 'no-store',
  });
  const data = (await bootstrap.json()) as BootstrapPayload;
  if (!bootstrap.ok) throw new Error(data.error || uiText('Не удалось открыть файл.'));
  Object.assign(state, {
    path: data.path,
    relativePath: data.relativePath,
    workspace: data.workspace,
    ticket: data.ticket,
    user: data.user,
    color: data.color,
  });
  gitHistoryPanel.setAvailable(true);
  workspaceTabs.confirmPath(data.path, data.relativePath, data.ticket);
  applyDocumentPermissions(state, editor);
  commentActions.refresh();
  const contextName = data.ticket ? uiText('тикет «{0}»', data.ticket.title) : data.workspace;
  requiredElement('#document-name').textContent = `${data.relativePath} · ${contextName}`;
  editor.setValue(decodeBase64(data.textBase64));
  syntaxDiagnostics.refresh();
  if (!requestedLine) workspaceTabs.restore(editor, data.path);
  if (data.readOnly) {
    configureReadOnlyReview({ data, editor, requestedLine, setStatus });
    reportReadOnlyOpen(token, hash.get('launch'), 'opened');
    return;
  }
  collaborationPanel.refresh();
  void ticketPanel.initialise();
  agentConnection = createAgentConnection({
    token,
    onMessage: handleMessage,
    onOpen: () => {
      reviewRefresh.reset();
      send({
        type: 'open',
        path: state.path,
        textBase64: encodeBase64(editor.getValue()),
        crdt: 'yjs-v1',
        variants: 'compact-v1',
        ...(state.ticket ? { ticketId: state.ticket.id } : {}),
      });
    },
    onWaiting: (_delay, error = '') => {
      reviewRefresh.reset();
      state.readyDocumentId = '';
      state.ready = false;
      state.viewReady = false;
      recoveryBanner.retry();
      refreshWriteControls();
      setStatus(error || uiText('Desktop Agent отключён – ожидается автоматическое переподключение…'), true);
    },
  });
}
start().catch((error: unknown) => {
  if (readOnlyMode) reportReadOnlyOpen(token, hash.get('launch'), 'failed');
  setStatus(error instanceof Error ? error.message : String(error), true);
});
window.addEventListener('beforeunload', () => {
  workspaceTabs.remember(editor);
  void closeActiveDocument({ flush: false });
  ticketPanel.dispose();
  deletedBranchesPanel.dispose();
  keyReplacementPanel.dispose();
  localisationAuditPanel.dispose();
  helpPanel.dispose();
  aiLocalisationPanel.dispose();
  notificationCenter.dispose();
  repositorySyncPanel.dispose();
  editingMode.flushSuggestion();
  editingMode.dispose();
  state.reviewDocument?.dispose();
  presenceController.dispose();
  historyPanel.dispose();
  gitHistoryPanel.dispose();
  documentVariants.dispose();
  scrollSync.dispose();
  reviewRefresh.dispose();
  refreshDecorations.dispose();
  themedSelects.dispose();
  collaborationRefresh.dispose();
  spellcheck.dispose();
  syntaxDiagnostics.dispose();
  workspaceRuntime.dispose();
  reviewNavigation.dispose();
  commentActions.dispose();
  textStatistics.dispose();
  suggestionContextMenu.dispose();
  appbarLayout.dispose();
  agentConnection?.dispose();
  gitConflictDiff.dispose();
  discussionEditor.dispose();
  collaborationPanel.dispose();
});
