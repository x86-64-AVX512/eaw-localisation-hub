import { initAdminTabs } from '/panel_admin.js';

const I18N = {
  ru: {
    langLabel: 'Язык',
    langAuto: 'Авто',
    refresh: 'Обновить',
    tabAgent: 'Agent и настройки',
    tabAccount: 'Аккаунт',
    tabGit: 'Настройки Git',
    tabCli: 'Доступ CLI',
    tabUpdates: 'Обновления',
    tabAdmin: 'Команда / Админ',
    tabAudit: 'Журнал аудита',
    tabBackups: 'Бэкапы',
    agentSettingsHeading: 'Настройка Desktop Agent',
    serverUrl: 'Сервер WebSocket',
    repoPath: 'Репозиторий EaW',
    browse: 'Обзор…',
    displayName: 'Имя участника',
    cursorColor: 'Цвет',
    autostartLabel: 'Запускать Agent вместе с Windows',
    keepTrayLabel: 'После закрытия оставлять в области уведомлений',
    saveConfig: 'Сохранить настройки',
    startAgent: 'Запустить Agent',
    stopAgent: 'Остановить Agent',
    openReview: 'Запустить Review',
    statusHeading: 'Состояние',
    updateClientBtn: 'Обновить клиент…',
    checkNow: 'Проверить сейчас',
    installCodex: 'Установить Codex CLI',
    showLogs: 'Показать логи',
    gitCardHeading: 'Git – текущая ветка репозитория (не обновление клиента)',
    gitCheckAgain: 'Проверить снова',
    gitUpdateRepoNow: 'Обновить репозиторий сейчас',
    gitSettingsBtn: 'Настройки Git…',
    accountHeading: 'Учётная запись Hub',
    passwordWarning:
      'ВАЖНО: придумайте отдельный пароль только для этого сервера. Не используйте пароль от GitHub, Discord, почты, банка или любого другого сайта.',
    password: 'Пароль',
    passwordConfirm: 'Повтор нового пароля',
    inviteOrRecovery: 'Приглашение / код восстановления',
    login: 'Войти по паролю',
    redeemInvite: 'Регистрация по приглашению',
    recoverPassword: 'Восстановить по коду',
    checkAccount: 'Проверить вход',
    logout: 'Выйти и удалить токен',
    recoveryPrompt: 'Сохраните одноразовый код восстановления в надёжном месте и подтвердите:',
    copy: 'Скопировать',
    confirmRecovery: 'Подтвердить сохранение',
    discardRecovery: 'Отменить код',
    changePasswordHeading: 'Смена пароля',
    currentPassword: 'Текущий пароль',
    newPassword: 'Новый пароль',
    changePassword: 'Изменить мой пароль',
    gitSyncSettingsHeading: 'Git – настройки для выбранного репозитория',
    gitAutoFetch: 'Автоматически проверять новые коммиты (git fetch)',
    gitAutoPull: 'Автоматически обновлять текущую ветку (только fast-forward)',
    gitSound: 'Звуковой сигнал при блокировке обновления',
    gitFlash: 'Мигание окна при блокировке обновления',
    gitNotify: 'Уведомление Windows о блокировке обновления',
    gitInterval: 'Интервал проверки (мин.)',
    gitSafetyNote:
      'При локальных изменениях, конфликтах или неподтверждённых правках Review ветка не меняется. Никаких reset, stash, rebase, коммитов и push.',
    save: 'Сохранить',
    cliHeading: 'Доступ CLI (eaw-hub)',
    cliMode: 'Режим CLI',
    cliOff: 'Выключено',
    cliRead: 'Только чтение',
    cliWrite: 'Чтение и изменения',
    apply: 'Применить',
    cliGrantName: 'Название токена',
    cliGrantTtl: 'Срок (минут)',
    cliIssue: 'Выдать доступ',
    cliTokenHint: 'Одноразовый токен CLI (скопируйте и передайте нужному инструменту):',
    updatesHeading: 'Обновление клиента',
    updateCheck: 'Проверить обновления',
    updateInstall: 'Скачать и установить',
    cancel: 'Отменить',
    agentRunning: 'Agent: запущен',
    agentStopped: 'Agent: остановлен',
    agentOther: 'Agent: другая установка',
    serverChecking: 'Сервер: проверка…',
    serverAvailable: 'Сервер: доступен',
    serverUnavailable: 'Сервер: недоступен',
    tokenChecking: 'Токен: проверка…',
    tokenValid: 'Токен: действует',
    tokenTempPassword: 'Токен: действует; смените временный пароль',
    tokenMissing: 'Токен: отсутствует',
    tokenExpired: 'Токен: истёк или отозван – войдите снова',
    tokenUnknown: 'Токен: состояние неизвестно',
    versionActual: 'Версия актуальна',
    versionUpdateAvailable: 'Доступно обновление',
    versionServerNeedsUpdate: 'Сервер требует обновления',
    versionProtocolMismatch: 'Протокол несовместим',
    versionUnchecked: 'Обновление не проверено',
    checkedLabel: 'Проверка',
    confirmedLabel: 'Токен подтверждён',
    codexInstalled: 'Codex CLI: установлен',
    codexMissing: 'Codex CLI: не найден',
    gitAutoFetchOn: 'Авто-fetch: вкл.',
    gitAutoFetchOff: 'Авто-fetch: выкл.',
    gitAutoPullOn: 'автообновление ветки: вкл.',
    gitAutoPullOff: 'автообновление ветки: выкл.',
    gitNewCommits: 'новых коммитов',
    gitLastCheck: 'Последняя проверка',
    gitNeverChecked: 'ещё не было',
    gitCheckingNow: 'Проверка выполняется…',
    gitUpdatingNow: 'Обновление выполняется…',
    gitAutoOff: 'Автопроверка выключена.',
    gitSchedulePending: 'Расписание пока недоступно.',
    gitNextIn: 'Следующая через',
    gitNextSoon: 'Следующая: скоро…',
    gitStartAgentHint: 'Запустите Agent для отслеживания ветки Git.',
    gitPickRepoHint: 'Выберите корректный репозиторий EaW.',
    gitRepoMismatch:
      'Путь к репозиторию был изменён и ещё не сохранён. Сначала нажмите «Сохранить настройки» на вкладке «Agent и настройки», чтобы загрузить настройки Git для нового репозитория.',
    passwordMismatch: 'Пароль и подтверждение пароля не совпадают.',
    revoke: 'Отозвать',
    noGrants: 'Активных токенов CLI нет.',
    cliNeedsAgent: 'Запустите Desktop Agent, чтобы управлять доступом CLI.',
    accountSignedOut: 'Токен входа для выбранного сервера не сохранён.',
    accountHasToken: 'Токен входа сохранён в Windows Credential Manager.',
    updateIdle: 'Нажмите «Проверить обновления», чтобы сверить версию с GitHub Releases.',
    copied: 'Скопировано в буфер обмена.',
    adminSessionHeading: 'Сессия управления командой и сервером',
    adminSessionHint:
      'Для управления командой нужен сохранённый вход с ролью admin или senior translator и повторный ввод пароля. Для чувствительных действий пароль действует 100 секунд.',
    adminOpenSession: 'Подтвердить пароль',
    adminCloseSession: 'Завершить сессию',
    adminUsersHeading: 'Пользователи',
    colUser: 'Пользователь',
    colRoles: 'Роли',
    colStatus: 'Статус',
    colPassword: 'Пароль',
    colRecovery: 'Восстановление',
    userAllowRecovery: 'Разрешить новый код',
    userDelete: 'Удалить аккаунт',
    saveRoles: 'Сохранить роли',
    tempPwLabel: 'Временный пароль (мин. 12 символов, пользователь обязан сменить после входа):',
    generate: 'Сгенерировать',
    setTempPw: 'Установить',
    adminInvitesHeading: 'Приглашения',
    inviteUses: 'Макс. использований',
    inviteHours: 'Срок (часов)',
    createInvite: 'Создать приглашение',
    inviteCreatedHint: 'Одноразовый код приглашения (показывается только сейчас):',
    colUsed: 'Использовано',
    colExpires: 'Истекает',
    auditHeading: 'Журнал действий администратора',
    auditAll: 'Все действия',
    auditTickets: 'Тикеты',
    auditComments: 'Комментарии',
    auditSuggestions: 'Правки',
    auditReservations: 'Брони',
    auditEdits: 'Редактирование текста',
    auditAccounts: 'Управление аккаунтами',
    auditHistory: 'История',
    auditShow: 'Показать',
    colTime: 'Время',
    colAction: 'Действие',
    colOutcome: 'Результат',
    colTarget: 'Объект',
    auditOlder: 'Более ранние',
    backupsHeading: 'Зашифрованные резервные копии сервера',
    backupDest: 'Каталог копий',
    backupKeep: 'Хранить копий (1–365)',
    backupTime: 'Время (HH:MM:SS)',
    backupRunNow: 'Создать резервную копию сейчас',
    backupScheduleBtn: 'Включить ежедневное расписание',
    backupPassHeading: 'Пароль шифрования резервных копий',
    backupPassHint:
      'Минимум 12 символов. Сохраняется в Windows Credential Manager (EaWLocalisationHub.BackupPassphrase). Потерянный пароль восстановить нельзя.',
  },
  en: {
    langLabel: 'Language',
    langAuto: 'Auto',
    refresh: 'Refresh',
    tabAgent: 'Agent & Settings',
    tabAccount: 'Account',
    tabGit: 'Git Settings',
    tabCli: 'CLI Access',
    tabUpdates: 'Updates',
    tabAdmin: 'Team / Admin',
    tabAudit: 'Audit Log',
    tabBackups: 'Backups',
    agentSettingsHeading: 'Desktop Agent Settings',
    serverUrl: 'WebSocket Server',
    repoPath: 'EaW Repository',
    browse: 'Browse…',
    displayName: 'Display name',
    cursorColor: 'Color',
    autostartLabel: 'Start Agent with Windows',
    keepTrayLabel: 'Keep running in the notification area after closing',
    saveConfig: 'Save settings',
    startAgent: 'Start Agent',
    stopAgent: 'Stop Agent',
    openReview: 'Open Review',
    statusHeading: 'Status',
    updateClientBtn: 'Update client…',
    checkNow: 'Check now',
    installCodex: 'Install Codex CLI',
    showLogs: 'Show logs',
    gitCardHeading: 'Git – current repository branch (not client updates)',
    gitCheckAgain: 'Check again',
    gitUpdateRepoNow: 'Update repository now',
    gitSettingsBtn: 'Git settings…',
    accountHeading: 'Hub Account',
    passwordWarning:
      'IMPORTANT: create a separate password only for this server. Do not reuse passwords from GitHub, Discord, email, banking, or any other site.',
    password: 'Password',
    passwordConfirm: 'Confirm new password',
    inviteOrRecovery: 'Invite / recovery code',
    login: 'Sign in with password',
    redeemInvite: 'Register with invite',
    recoverPassword: 'Recover with code',
    checkAccount: 'Verify sign-in',
    logout: 'Sign out & remove token',
    recoveryPrompt: 'Save this one-time recovery code in a safe place and confirm:',
    copy: 'Copy',
    confirmRecovery: 'Confirm saved',
    discardRecovery: 'Discard code',
    changePasswordHeading: 'Change Password',
    currentPassword: 'Current password',
    newPassword: 'New password',
    changePassword: 'Change my password',
    gitSyncSettingsHeading: 'Git – settings for selected repository',
    gitAutoFetch: 'Automatically check for new commits (git fetch)',
    gitAutoPull: 'Automatically update current branch (fast-forward only)',
    gitSound: 'Play sound when update is blocked',
    gitFlash: 'Flash window when update is blocked',
    gitNotify: 'Windows notification when update is blocked',
    gitInterval: 'Check interval (min)',
    gitSafetyNote:
      'Branch is never modified when local changes, conflicts, or unconfirmed Review edits exist. No reset, stash, rebase, commit, or push.',
    save: 'Save',
    cliHeading: 'CLI Access (eaw-hub)',
    cliMode: 'CLI mode',
    cliOff: 'Disabled',
    cliRead: 'Read only',
    cliWrite: 'Read and write',
    apply: 'Apply',
    cliGrantName: 'Grant label',
    cliGrantTtl: 'Lifetime (minutes)',
    cliIssue: 'Issue grant',
    cliTokenHint: 'One-time CLI token (copy and pass to your tool):',
    updatesHeading: 'Client Updates',
    updateCheck: 'Check for updates',
    updateInstall: 'Download and install',
    cancel: 'Cancel',
    agentRunning: 'Agent: running',
    agentStopped: 'Agent: stopped',
    agentOther: 'Agent: other installation',
    serverChecking: 'Server: checking…',
    serverAvailable: 'Server: reachable',
    serverUnavailable: 'Server: unreachable',
    tokenChecking: 'Token: checking…',
    tokenValid: 'Token: valid',
    tokenTempPassword: 'Token: valid; change your temporary password',
    tokenMissing: 'Token: missing',
    tokenExpired: 'Token: expired or revoked – sign in again',
    tokenUnknown: 'Token: status unknown',
    versionActual: 'Up to date',
    versionUpdateAvailable: 'Update available',
    versionServerNeedsUpdate: 'Server needs update',
    versionProtocolMismatch: 'Protocol mismatch',
    versionUnchecked: 'Update not checked',
    checkedLabel: 'Checked',
    confirmedLabel: 'Token confirmed',
    codexInstalled: 'Codex CLI: installed',
    codexMissing: 'Codex CLI: not found',
    gitAutoFetchOn: 'Auto-fetch: on',
    gitAutoFetchOff: 'Auto-fetch: off',
    gitAutoPullOn: 'auto-update branch: on',
    gitAutoPullOff: 'auto-update branch: off',
    gitNewCommits: 'new commits',
    gitLastCheck: 'Last check',
    gitNeverChecked: 'never',
    gitCheckingNow: 'Checking…',
    gitUpdatingNow: 'Updating…',
    gitAutoOff: 'Automatic checks are off.',
    gitSchedulePending: 'Schedule unavailable yet.',
    gitNextIn: 'Next in',
    gitNextSoon: 'Next: soon…',
    gitStartAgentHint: 'Start Agent to track the Git branch.',
    gitPickRepoHint: 'Select a valid EaW repository.',
    gitRepoMismatch:
      'The repository path was changed and has not been saved yet. Click "Save settings" on the "Agent & Settings" tab first so Git settings load for the new repository.',
    passwordMismatch: 'Password and confirmation do not match.',
    revoke: 'Revoke',
    noGrants: 'No active CLI grants.',
    cliNeedsAgent: 'Start Desktop Agent to manage CLI access.',
    accountSignedOut: 'No saved sign-in token for this server.',
    accountHasToken: 'Sign-in token stored in Windows Credential Manager.',
    updateIdle: 'Click "Check for updates" to query GitHub Releases.',
    copied: 'Copied to clipboard.',
    adminSessionHeading: 'Team & Server Management Session',
    adminSessionHint:
      'Managing the team requires a saved admin or senior translator sign-in and password re-entry. Fresh confirmation stays valid for 100 seconds.',
    adminOpenSession: 'Confirm password',
    adminCloseSession: 'Close session',
    adminUsersHeading: 'Users',
    colUser: 'User',
    colRoles: 'Roles',
    colStatus: 'Status',
    colPassword: 'Password',
    colRecovery: 'Recovery',
    userAllowRecovery: 'Allow new code',
    userDelete: 'Delete account',
    saveRoles: 'Save roles',
    tempPwLabel: 'Temporary password (min 12 chars, user must change it after sign-in):',
    generate: 'Generate',
    setTempPw: 'Set password',
    adminInvitesHeading: 'Invites',
    inviteUses: 'Max uses',
    inviteHours: 'Lifetime (hours)',
    createInvite: 'Create invite',
    inviteCreatedHint: 'One-time invite code (shown only once):',
    colUsed: 'Used',
    colExpires: 'Expires',
    auditHeading: 'Administrator Audit Log',
    auditAll: 'All actions',
    auditTickets: 'Tickets',
    auditComments: 'Comments',
    auditSuggestions: 'Suggestions',
    auditReservations: 'Reservations',
    auditEdits: 'Document edits',
    auditAccounts: 'Account management',
    auditHistory: 'History',
    auditShow: 'Show',
    colTime: 'Time',
    colAction: 'Action',
    colOutcome: 'Outcome',
    colTarget: 'Target',
    auditOlder: 'Older entries',
    backupsHeading: 'Encrypted Server Backups',
    backupDest: 'Backup directory',
    backupKeep: 'Keep backups (1–365)',
    backupTime: 'Daily time (HH:MM:SS)',
    backupRunNow: 'Create backup now',
    backupScheduleBtn: 'Enable daily schedule',
    backupPassHeading: 'Backup Encryption Passphrase',
    backupPassHint:
      'Minimum 12 characters. Stored in Windows Credential Manager (EaWLocalisationHub.BackupPassphrase). A lost passphrase cannot be recovered.',
  },
};

const hashParams = new URLSearchParams(location.hash.slice(1));
const TOKEN = hashParams.get('token') ?? '';
if (TOKEN) {
  history.replaceState(null, '', location.pathname);
}

let lang = 'ru';
let currentState = null;
let lastHealth = null;
let lastConfirmedAtIso = null;
let healthChecking = false;
let healthCheckPending = false;
let accountOpInFlight = false;
let pendingRecoveryCode = '';
let activeUpdateOpId = '';
let lastUpdateCheck = null;
let updatePollTimer = null;
let formHydrated = false;
let hydratedGitRepo = null;
let sensitiveEpoch = 0;

function t(key) {
  return (I18N[lang] && I18N[lang][key]) || I18N.ru[key] || key;
}

function applyI18n() {
  document.documentElement.lang = lang;
  for (const el of document.querySelectorAll('[data-i18n]')) {
    const key = el.getAttribute('data-i18n');
    if (key) el.textContent = t(key);
  }
}

function setTone(el, text, tone) {
  el.textContent = text;
  el.className = `${el.className.split(' ')[0]} tone-${tone}`;
}

function setBanner(text, kind = 'ok') {
  const el = document.getElementById('status-banner');
  if (!text) {
    el.classList.add('hidden');
    el.textContent = '';
    return;
  }
  el.textContent = text;
  el.className = `banner ${kind}`;
}

function pad2(n) {
  return String(n).padStart(2, '0');
}

function formatDateTime(iso) {
  if (!iso) return '–';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return '–';
  return `${pad2(d.getDate())}.${pad2(d.getMonth() + 1)}.${d.getFullYear()} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function formatShortDateTime(iso) {
  if (!iso) return t('gitNeverChecked');
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return t('gitNeverChecked');
  return `${pad2(d.getDate())}.${pad2(d.getMonth() + 1)} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

async function api(path, options = {}) {
  const headers = {
    Authorization: `Bearer ${TOKEN}`,
    ...(options.body !== undefined ? { 'Content-Type': 'application/json' } : {}),
  };
  const response = await fetch(path, {
    method: options.method || 'GET',
    headers,
    body: options.body !== undefined ? JSON.stringify(options.body) : undefined,
    cache: 'no-store',
  });
  const text = await response.text();
  let data = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    data = { error: text };
  }
  if (!response.ok) {
    const msg =
      (data && (data.error?.message || data.error || data.message)) ||
      `HTTP ${response.status}`;
    const err = new Error(String(msg));
    err.status = response.status;
    err.reauthRequired = Boolean(data && data.reauthRequired);
    throw err;
  }
  return data;
}

let adminTabs = null;

function selectTab(name) {
  for (const tab of document.querySelectorAll('.tab')) {
    tab.classList.toggle('active', tab.dataset.tab === name);
  }
  for (const panel of document.querySelectorAll('.panel')) {
    panel.classList.toggle('active', panel.id === `tab-${name}`);
  }
  if (name === 'cli') void loadCliSettings();
  if (name === 'updates') void refreshUpdateStatus();
  if (adminTabs) adminTabs.onTabSelected(name);
}

function renderHealth() {
  const serverEl = document.getElementById('st-server');
  const tokenEl = document.getElementById('st-token');
  const versionEl = document.getElementById('st-version');
  const tsEl = document.getElementById('st-timestamps');

  if (!lastHealth) {
    setTone(serverEl, t('serverChecking'), 'muted');
    setTone(tokenEl, t('tokenChecking'), 'muted');
    setTone(
      versionEl,
      currentState ? `${t('versionUnchecked')}: ${currentState.version}, EHSP ${currentState.protocol}` : '—',
      'muted',
    );
    tsEl.textContent = '';
    return;
  }

  const h = lastHealth;
  if (h.serverReachable) {
    setTone(serverEl, `${t('serverAvailable')} (${h.serverVersion || '?'})`, 'ok');
    if (h.serverProtocol !== h.clientProtocol) {
      setTone(
        versionEl,
        `${t('versionProtocolMismatch')}: ${h.clientProtocol} / ${h.serverProtocol}`,
        'error',
      );
    } else if (h.versionComparison === null || h.versionComparison === undefined) {
      setTone(versionEl, `${h.clientVersion} / ${h.serverVersion}`, 'warn');
    } else if (h.versionComparison < 0) {
      setTone(
        versionEl,
        `${t('versionUpdateAvailable')}: ${h.clientVersion} → ${h.serverVersion}`,
        'warn',
      );
    } else if (h.versionComparison > 0) {
      setTone(
        versionEl,
        `${h.clientVersion}; ${t('versionServerNeedsUpdate')} (${h.serverVersion})`,
        'info',
      );
    } else {
      setTone(
        versionEl,
        `${t('versionActual')}: ${h.clientVersion}, EHSP ${h.serverProtocol}`,
        'ok',
      );
    }
  } else {
    setTone(serverEl, t('serverUnavailable'), 'error');
    setTone(versionEl, `${h.clientVersion}; ${t('versionUnchecked')}`, 'warn');
  }

  switch (h.tokenState) {
    case 'valid':
      setTone(
        tokenEl,
        `${t('tokenValid')}${h.displayName ? ` (${h.displayName})` : ''}`,
        'ok',
      );
      break;
    case 'temporary-password':
      setTone(tokenEl, t('tokenTempPassword'), 'warn');
      break;
    case 'missing':
      setTone(tokenEl, t('tokenMissing'), 'warn');
      break;
    case 'expired':
      setTone(tokenEl, t('tokenExpired'), 'error');
      break;
    default:
      setTone(tokenEl, t('tokenUnknown'), 'warn');
      break;
  }

  tsEl.textContent = `${t('checkedLabel')}: ${formatDateTime(h.checkedAt)}\n${t('confirmedLabel')}: ${formatDateTime(lastConfirmedAtIso)}`;

  const accSummary = document.getElementById('account-summary');
  if (h.tokenState === 'valid' || h.tokenState === 'temporary-password') {
    const roles = Array.isArray(h.roles) && h.roles.length ? h.roles.join(', ') : 'user';
    accSummary.textContent = `${h.displayName || ''} (${roles})`;
  } else if (h.tokenState === 'missing') {
    accSummary.textContent = t('accountSignedOut');
  } else if (h.tokenState === 'expired') {
    accSummary.textContent = t('tokenExpired');
  }
}

async function runHealthCheck() {
  if (healthChecking) {
    healthCheckPending = true;
    return;
  }
  healthChecking = true;
  const epoch = sensitiveEpoch;
  const btn = document.getElementById('btn-check-now');
  btn.disabled = true;
  setTone(document.getElementById('st-server'), t('serverChecking'), 'muted');
  setTone(document.getElementById('st-token'), t('tokenChecking'), 'muted');
  try {
    const server = document.getElementById('cfg-server').value.trim();
    const res = await api('/api/panel/health-check', {
      method: 'POST',
      body: { server },
    });
    if (epoch !== sensitiveEpoch) return;
    lastHealth = res;
    if (res.confirmedAt) lastConfirmedAtIso = res.confirmedAt;
    renderHealth();
  } catch (err) {
    if (epoch === sensitiveEpoch) setBanner(err.message, 'error');
  } finally {
    healthChecking = false;
    btn.disabled = false;
    if (healthCheckPending) {
      healthCheckPending = false;
      void runHealthCheck();
    }
  }
}

function formatGitTiming(st, settings) {
  const last = formatShortDateTime(st?.checkedAt);
  let next = t('gitSchedulePending');
  if (st && (st.stage === 'checking' || st.stage === 'fetching')) {
    next = t('gitCheckingNow');
  } else if (st && st.stage === 'updating') {
    next = t('gitUpdatingNow');
  } else if (settings && !settings.autoFetch && !settings.autoPull) {
    next = t('gitAutoOff');
  } else if (st && st.nextCheckAt) {
    const targetMs = Date.parse(st.nextCheckAt);
    if (!Number.isNaN(targetMs)) {
      const secs = Math.max(0, Math.ceil((targetMs - Date.now()) / 1000));
      if (secs > 0) {
        const mins = Math.floor(secs / 60);
        const rem = secs % 60;
        next = `${t('gitNextIn')} ${pad2(mins)}:${pad2(rem)}`;
      } else {
        next = t('gitNextSoon');
      }
    }
  }
  return `${t('gitLastCheck')}: ${last} | ${next}`;
}

function renderGitCard() {
  const summaryEl = document.getElementById('home-git-summary');
  const timingEl = document.getElementById('home-git-timing');
  const checkBtn = document.getElementById('btn-home-git-check');
  const updateBtn = document.getElementById('btn-home-git-update');

  const cfg = currentState?.config || {};
  const gitSync = currentState?.gitSync || {};
  const settings = gitSync.settings || {};
  const st = gitSync.status || null;
  const running = Boolean(currentState?.agent?.running);

  const autoLine = `${settings.autoFetch ? t('gitAutoFetchOn') : t('gitAutoFetchOff')}; ${settings.autoPull ? t('gitAutoPullOn') : t('gitAutoPullOff')}`;

  if (!cfg.Repo) {
    setTone(summaryEl, `${autoLine}\n${t('gitPickRepoHint')}`, 'muted');
    timingEl.textContent = '';
    checkBtn.disabled = true;
    updateBtn.disabled = true;
    return;
  }
  if (!running || !st) {
    setTone(summaryEl, `${autoLine}\n${t('gitStartAgentHint')}`, 'muted');
    timingEl.textContent = formatGitTiming(st, settings);
    checkBtn.disabled = !running;
    updateBtn.disabled = !running;
    return;
  }

  const busy = st.stage === 'checking' || st.stage === 'fetching' || st.stage === 'updating';
  checkBtn.disabled = busy;
  updateBtn.disabled = busy;

  const behindPart = typeof st.behind === 'number' ? ` | ${t('gitNewCommits')}: ${st.behind}` : '';
  const branchLine = `${st.branch || ''}${behindPart}`;
  const lines = [autoLine, branchLine, st.message || ''].filter(Boolean);

  let tone = 'muted';
  if (st.stage === 'current' || st.stage === 'updated') tone = 'ok';
  else if (st.stage === 'blocked' && (st.behind || 0) > 0) tone = 'error';
  else if (st.stage === 'error' || st.stage === 'blocked') tone = 'warn';
  setTone(summaryEl, lines.join('\n'), tone);
  timingEl.textContent = formatGitTiming(st, st.settings || settings);
}

function renderState(state) {
  currentState = state;
  lang = state.language === 'en' ? 'en' : 'ru';
  applyI18n();

  document.getElementById('app-version').textContent = `v${state.version} · EHSP ${state.protocol}`;
  document.getElementById('language-select').value = state.languagePreference || 'auto';

  const pill = document.getElementById('agent-pill');
  const stAgent = document.getElementById('st-agent');
  if (state.agent.running) {
    const label = `${t('agentRunning')} (PID ${state.agent.pid})`;
    pill.textContent = label;
    pill.className = 'pill pill-ok';
    setTone(stAgent, label, 'ok');
  } else if (state.agent.otherInstallation) {
    pill.textContent = t('agentOther');
    pill.className = 'pill pill-warn';
    setTone(stAgent, t('agentOther'), 'warn');
  } else {
    pill.textContent = t('agentStopped');
    pill.className = 'pill pill-muted';
    setTone(stAgent, t('agentStopped'), 'muted');
  }

  document.getElementById('btn-agent-start').disabled = state.agent.running || state.agent.otherInstallation;
  document.getElementById('btn-agent-stop').disabled = !state.agent.running;

  const stCodex = document.getElementById('st-codex');
  stCodex.textContent = state.codex.installed
    ? `${t('codexInstalled')} (${state.codex.path})`
    : t('codexMissing');

  const cfg = state.config || {};
  if (!formHydrated) {
    formHydrated = true;
    document.getElementById('cfg-server').value = cfg.Server || 'wss://eawhub.mooo.com:10443';
    document.getElementById('cfg-repo').value = cfg.Repo || '';
    document.getElementById('cfg-user').value = cfg.User || '';
    const color = /^#[0-9a-fA-F]{6}$/.test(cfg.Color || '') ? cfg.Color : '#6aa9ff';
    document.getElementById('cfg-color').value = color;
    document.getElementById('cfg-color-picker').value = color;
    document.getElementById('cfg-keep-tray').checked = Boolean(cfg.KeepInTray);
    if (cfg.User) document.getElementById('acc-name').value = cfg.User;
  }
  const gitRepoKey = (state.gitSync?.repo || '').trim().toLowerCase();
  if (hydratedGitRepo !== gitRepoKey) {
    hydratedGitRepo = gitRepoKey;
    const settings = state.gitSync?.settings || {};
    document.getElementById('git-autofetch').checked = Boolean(settings.autoFetch);
    document.getElementById('git-autopull').checked = Boolean(settings.autoPull);
    document.getElementById('git-sound').checked = settings.sound !== false;
    document.getElementById('git-flash').checked = settings.flash !== false;
    document.getElementById('git-notify').checked = settings.notification !== false;
    document.getElementById('git-interval').value = String(settings.intervalMinutes || 5);
  }
  document.getElementById('cfg-autostart').checked = Boolean(state.autostart?.enabled);
  document.getElementById('cfg-keep-tray').disabled = Boolean(state.nativeTray);

  if (!lastHealth) {
    document.getElementById('account-summary').textContent = state.account?.hasStoredToken
      ? t('accountHasToken')
      : t('accountSignedOut');
  }

  renderHealth();
  renderGitCard();
  if (!activeUpdateOpId) {
    const pick = selectIdleUpdateRecord(state.update);
    if (pick) renderUpdate(pick);
  }
}

function selectIdleUpdateRecord(persisted) {
  if (!lastUpdateCheck) return persisted || null;
  if (!persisted || !persisted.UpdatedAt) return lastUpdateCheck;
  const checkMs = Date.parse(lastUpdateCheck.UpdatedAt || '');
  const persistedMs = Date.parse(persisted.UpdatedAt || '');
  if (!Number.isNaN(persistedMs) && !Number.isNaN(checkMs) && persistedMs > checkMs) {
    lastUpdateCheck = null;
    return persisted;
  }
  return lastUpdateCheck;
}

function renderUpdate(record) {
  if (activeUpdateOpId && record && record.OperationId !== activeUpdateOpId) {
    return;
  }
  const box = document.getElementById('update-summary');
  const progressWrap = document.getElementById('update-progress-wrap');
  const progressFill = document.getElementById('update-progress-fill');
  const progressText = document.getElementById('update-progress-text');
  const cancelBtn = document.getElementById('btn-update-cancel');

  if (!record || !record.Stage) {
    if (activeUpdateOpId) return;
    box.textContent = t('updateIdle');
    progressWrap.classList.add('hidden');
    cancelBtn.classList.add('hidden');
    return;
  }
  const lines = [
    `Stage: ${record.Stage}${record.Version ? ` (${record.Version})` : ''}`,
    record.Message || '',
  ].filter(Boolean);
  box.textContent = lines.join('\n');

  const inProgress = ['starting', 'checking', 'downloading', 'verifying', 'installing'].includes(record.Stage);
  if (typeof record.ProgressPercent === 'number') {
    progressWrap.classList.remove('hidden');
    progressFill.style.width = `${Math.max(0, Math.min(100, record.ProgressPercent))}%`;
    progressText.textContent =
      record.BytesTotal > 0
        ? `${record.ProgressPercent}% (${Math.round(record.BytesReceived / 1024)} / ${Math.round(record.BytesTotal / 1024)} KiB)`
        : `${record.ProgressPercent}%`;
  } else {
    progressWrap.classList.add('hidden');
  }

  const cancellable =
    activeUpdateOpId &&
    ['starting', 'checking', 'downloading', 'verifying'].includes(record.Stage);
  cancelBtn.classList.toggle('hidden', !cancellable);

  const installBtn = document.getElementById('btn-update-install');
  if (!inProgress) {
    if (updatePollTimer) {
      clearTimeout(updatePollTimer);
      updatePollTimer = null;
    }
    if (!activeUpdateOpId || record.OperationId === activeUpdateOpId) {
      activeUpdateOpId = '';
      installBtn.disabled = false;
    }
  } else if (activeUpdateOpId) {
    installBtn.disabled = true;
  }
}

async function refreshState(silent = false) {
  try {
    const state = await api('/api/panel/state');
    renderState(state);
    if (state.afterUpdate && state.update?.Message && !silent) {
      const kind =
        state.update.Stage === 'error'
          ? 'error'
          : state.update.Stage === 'restart-required'
            ? 'warn'
            : 'ok';
      setBanner(state.update.Message, kind);
    }
  } catch (err) {
    if (!silent) setBanner(err.message, 'error');
  }
}

async function loadCliSettings() {
  const list = document.getElementById('cli-grants-list');
  try {
    const res = await api('/api/panel/cli/settings');
    const data = res.data || res;
    document.getElementById('cli-mode').value = data.mode || 'off';
    list.replaceChildren();
    const grants = Array.isArray(data.grants) ? data.grants : [];
    if (grants.length === 0) {
      const empty = document.createElement('p');
      empty.className = 'muted';
      empty.textContent = t('noGrants');
      list.appendChild(empty);
      return;
    }
    for (const grant of grants) {
      const row = document.createElement('div');
      row.className = 'grant-row';
      const info = document.createElement('span');
      const exp = grant.expiresAt ? new Date(grant.expiresAt).toLocaleString() : '';
      info.textContent = `${grant.label || grant.id} · ${grant.scope || ''} · ${exp}`;
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'btn-danger';
      btn.textContent = t('revoke');
      btn.addEventListener('click', async () => {
        try {
          await api('/api/panel/cli/grants', {
            method: 'DELETE',
            body: { id: grant.id },
          });
          await loadCliSettings();
        } catch (err) {
          setBanner(err.message, 'error');
        }
      });
      row.append(info, btn);
      list.appendChild(row);
    }
  } catch (err) {
    list.replaceChildren();
    const msg = document.createElement('p');
    msg.className = 'muted';
    msg.textContent = err.message || t('cliNeedsAgent');
    list.appendChild(msg);
  }
}

async function refreshUpdateStatus() {
  const opId = activeUpdateOpId;
  try {
    const query = opId ? `?operationId=${encodeURIComponent(opId)}` : '';
    const res = await api(`/api/panel/update/status${query}`);
    if (opId !== activeUpdateOpId) return;
    if (opId) {
      if (res.operationError) {
        renderUpdate(res.operationError);
        return;
      }
      if (res.status && res.status.OperationId === opId) {
        renderUpdate(res.status);
      }
      return;
    }
    renderUpdate(selectIdleUpdateRecord(res.status || res.operationError || null));
  } catch (err) {
    setBanner(err.message, 'error');
  }
}

function scheduleUpdatePoll() {
  if (updatePollTimer) {
    clearTimeout(updatePollTimer);
    updatePollTimer = null;
  }
  const opId = activeUpdateOpId;
  if (!opId) return;
  updatePollTimer = setTimeout(async () => {
    updatePollTimer = null;
    if (opId !== activeUpdateOpId) return;
    await refreshUpdateStatus();
    if (opId === activeUpdateOpId) scheduleUpdatePoll();
  }, 600);
}

function currentConfigPayload() {
  return {
    Server: document.getElementById('cfg-server').value.trim(),
    Repo: document.getElementById('cfg-repo').value.trim(),
    User: document.getElementById('cfg-user').value.trim(),
    Color: document.getElementById('cfg-color').value.trim(),
    KeepInTray: document.getElementById('cfg-keep-tray').checked,
  };
}

async function triggerGitAction(action) {
  try {
    const repo = document.getElementById('cfg-repo').value.trim();
    const body = { repo, action };
    if (action === 'update') {
      const stateRepo = (currentState?.gitSync?.repo || '').trim();
      const repoMatches =
        repo.length > 0 && stateRepo.toLowerCase() === repo.toLowerCase();
      body.checkout = repoMatches ? currentState?.gitSync?.checkout || null : null;
    }
    await api('/api/panel/git-sync/action', {
      method: 'POST',
      body,
    });
    setBanner(action === 'check' ? t('gitCheckAgain') : t('gitUpdateRepoNow'), 'ok');
    setTimeout(() => void refreshState(true), 800);
  } catch (err) {
    setBanner(err.message, 'error');
  }
}

function wireEvents() {
  for (const tab of document.querySelectorAll('.tab')) {
    tab.addEventListener('click', () => selectTab(tab.dataset.tab));
  }

  document.getElementById('cfg-color-picker').addEventListener('input', (e) => {
    document.getElementById('cfg-color').value = e.target.value;
  });
  document.getElementById('cfg-color').addEventListener('input', (e) => {
    if (/^#[0-9a-fA-F]{6}$/.test(e.target.value)) {
      document.getElementById('cfg-color-picker').value = e.target.value;
    }
  });

  document.getElementById('language-select').addEventListener('change', async (e) => {
    try {
      await api('/api/panel/language', {
        method: 'POST',
        body: { preference: e.target.value },
      });
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('cfg-autostart').addEventListener('change', async (e) => {
    try {
      await api('/api/panel/autostart', {
        method: 'POST',
        body: { enabled: e.target.checked },
      });
      setBanner('', 'ok');
    } catch (err) {
      e.target.checked = !e.target.checked;
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-pick-repo').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/pick-repo', {
        method: 'POST',
        body: { initial: document.getElementById('cfg-repo').value.trim() },
      });
      if (res.path) document.getElementById('cfg-repo').value = res.path;
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-save-config').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/config', { method: 'POST', body: currentConfigPayload() });
      if (res?.config?.Server) {
        document.getElementById('cfg-server').value = res.config.Server;
      }
      setBanner(t('saveConfig'), 'ok');
      await refreshState(true);
      void runHealthCheck();
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-agent-start').addEventListener('click', async () => {
    const btn = document.getElementById('btn-agent-start');
    btn.disabled = true;
    try {
      await api('/api/panel/agent/start', { method: 'POST', body: currentConfigPayload() });
      setBanner(t('agentRunning'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
      await refreshState(true);
    }
  });

  document.getElementById('btn-agent-stop').addEventListener('click', async () => {
    const btn = document.getElementById('btn-agent-stop');
    btn.disabled = true;
    try {
      await api('/api/panel/agent/stop', { method: 'POST' });
      setBanner(t('agentStopped'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
      await refreshState(true);
    }
  });

  document.getElementById('btn-open-review').addEventListener('click', async () => {
    try {
      await api('/api/panel/review/open', { method: 'POST' });
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-check-now').addEventListener('click', async () => {
    await refreshState(true);
    await runHealthCheck();
  });

  document.getElementById('btn-open-updates').addEventListener('click', async () => {
    selectTab('updates');
    if (activeUpdateOpId) return;
    try {
      const res = await api('/api/panel/update/check', { method: 'POST' });
      if (!activeUpdateOpId) {
        lastUpdateCheck = res.status || null;
        renderUpdate(res.status);
      }
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-home-git-check').addEventListener('click', () => triggerGitAction('check'));
  document.getElementById('btn-home-git-update').addEventListener('click', () => triggerGitAction('update'));
  document.getElementById('btn-home-git-settings').addEventListener('click', () => selectTab('git'));

  document.getElementById('btn-install-codex').addEventListener('click', async () => {
    try {
      await api('/api/panel/codex/install', { method: 'POST' });
      setBanner('Codex CLI installer launched.', 'ok');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-load-logs').addEventListener('click', async () => {
    const box = document.getElementById('agent-logs');
    try {
      const res = await api('/api/panel/logs');
      box.textContent = [res.out, res.err].filter(Boolean).join('\n--- stderr ---\n') || '(empty)';
      box.classList.remove('hidden');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  function setAccountButtonsDisabled(disabled) {
    for (const id of ['btn-login', 'btn-redeem', 'btn-recover-password', 'btn-logout']) {
      document.getElementById(id).disabled = disabled;
    }
  }

  // Account actions
  function clearSensitiveAccountState() {
    sensitiveEpoch += 1;
    pendingRecoveryCode = '';
    lastHealth = null;
    lastConfirmedAtIso = null;
    document.getElementById('recovery-code-value').textContent = '';
    document.getElementById('recovery-box').classList.add('hidden');
    document.getElementById('cli-token-value').textContent = '';
    document.getElementById('cli-token-box').classList.add('hidden');
    document.getElementById('acc-password').value = '';
    document.getElementById('acc-password-confirm').value = '';
    document.getElementById('acc-code').value = '';
    document.getElementById('pw-current').value = '';
    document.getElementById('pw-next').value = '';
    document.getElementById('pw-next-confirm').value = '';
    if (adminTabs) adminTabs.clearSensitiveState();
    renderHealth();
  }

  function showAccountUser(res) {
    clearSensitiveAccountState();
    const user = res.user || {};
    if (user.displayName) {
      document.getElementById('cfg-user').value = user.displayName;
      document.getElementById('acc-name').value = user.displayName;
    }
    if (res.recoveryCode) {
      pendingRecoveryCode = res.recoveryCode;
      document.getElementById('recovery-code-value').textContent = pendingRecoveryCode;
      document.getElementById('recovery-box').classList.remove('hidden');
    }
    void runHealthCheck();
  }

  document.getElementById('btn-check-me').addEventListener('click', () => void runHealthCheck());

  document.getElementById('btn-login').addEventListener('click', async () => {
    if (accountOpInFlight) return;
    accountOpInFlight = true;
    setAccountButtonsDisabled(true);
    const epoch = sensitiveEpoch;
    try {
      const res = await api('/api/panel/account/login', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          displayName: document.getElementById('acc-name').value.trim(),
          password: document.getElementById('acc-password').value,
        },
      });
      if (epoch !== sensitiveEpoch) return;
      document.getElementById('acc-password').value = '';
      showAccountUser(res);
      const syncWarn = res?.data?.agentSyncWarning || res?.agentSyncWarning;
      setBanner(syncWarn ? `${t('login')}: ${syncWarn}` : t('login'), syncWarn ? 'warn' : 'ok');
      await refreshState(true);
    } catch (err) {
      if (epoch === sensitiveEpoch) setBanner(err.message, 'error');
    } finally {
      accountOpInFlight = false;
      setAccountButtonsDisabled(false);
    }
  });

  document.getElementById('btn-redeem').addEventListener('click', async () => {
    if (accountOpInFlight) return;
    const pw = document.getElementById('acc-password').value;
    const confirm = document.getElementById('acc-password-confirm').value;
    if (pw !== confirm) {
      setBanner(t('passwordMismatch'), 'error');
      return;
    }
    accountOpInFlight = true;
    setAccountButtonsDisabled(true);
    const epoch = sensitiveEpoch;
    try {
      const res = await api('/api/panel/account/redeem', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          inviteCode: document.getElementById('acc-code').value.trim(),
          displayName: document.getElementById('acc-name').value.trim(),
          password: pw,
        },
      });
      if (epoch !== sensitiveEpoch) return;
      document.getElementById('acc-password').value = '';
      document.getElementById('acc-password-confirm').value = '';
      document.getElementById('acc-code').value = '';
      showAccountUser(res);
      const syncWarn = res?.data?.agentSyncWarning || res?.agentSyncWarning;
      setBanner(
        syncWarn ? `${t('redeemInvite')}: ${syncWarn}` : t('redeemInvite'),
        syncWarn ? 'warn' : 'ok',
      );
      await refreshState(true);
    } catch (err) {
      if (epoch === sensitiveEpoch) setBanner(err.message, 'error');
    } finally {
      accountOpInFlight = false;
      setAccountButtonsDisabled(false);
    }
  });

  document.getElementById('btn-recover-password').addEventListener('click', async () => {
    if (accountOpInFlight) return;
    const pw = document.getElementById('acc-password').value;
    const confirm = document.getElementById('acc-password-confirm').value;
    if (pw !== confirm) {
      setBanner(t('passwordMismatch'), 'error');
      return;
    }
    accountOpInFlight = true;
    setAccountButtonsDisabled(true);
    const epoch = sensitiveEpoch;
    try {
      const res = await api('/api/panel/account/password/recover', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          displayName: document.getElementById('acc-name').value.trim(),
          recoveryCode: document.getElementById('acc-code').value.trim(),
          newPassword: pw,
        },
      });
      if (epoch !== sensitiveEpoch) return;
      document.getElementById('acc-password').value = '';
      document.getElementById('acc-password-confirm').value = '';
      document.getElementById('acc-code').value = '';
      showAccountUser(res);
      const syncWarn = res?.data?.agentSyncWarning || res?.agentSyncWarning;
      setBanner(
        syncWarn ? `${t('recoverPassword')}: ${syncWarn}` : t('recoverPassword'),
        syncWarn ? 'warn' : 'ok',
      );
      await refreshState(true);
    } catch (err) {
      if (epoch === sensitiveEpoch) setBanner(err.message, 'error');
    } finally {
      accountOpInFlight = false;
      setAccountButtonsDisabled(false);
    }
  });

  document.getElementById('btn-copy-recovery').addEventListener('click', async () => {
    if (!pendingRecoveryCode) return;
    await navigator.clipboard.writeText(pendingRecoveryCode);
    setBanner(t('copied'), 'ok');
  });

  document.getElementById('btn-confirm-recovery').addEventListener('click', async () => {
    try {
      await api('/api/panel/account/recovery/confirm', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          recoveryCode: pendingRecoveryCode,
        },
      });
      pendingRecoveryCode = '';
      document.getElementById('recovery-code-value').textContent = '';
      document.getElementById('recovery-box').classList.add('hidden');
      setBanner(t('confirmRecovery'), 'ok');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-discard-recovery').addEventListener('click', async () => {
    try {
      await api('/api/panel/account/recovery/discard', {
        method: 'POST',
        body: { server: document.getElementById('cfg-server').value.trim() },
      });
      pendingRecoveryCode = '';
      document.getElementById('recovery-code-value').textContent = '';
      document.getElementById('recovery-box').classList.add('hidden');
      setBanner(t('discardRecovery'), 'warn');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-change-password').addEventListener('click', async () => {
    const nextPw = document.getElementById('pw-next').value;
    const confirmPw = document.getElementById('pw-next-confirm').value;
    if (nextPw !== confirmPw) {
      setBanner(t('passwordMismatch'), 'error');
      return;
    }
    try {
      await api('/api/panel/account/password/change', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          currentPassword: document.getElementById('pw-current').value,
          newPassword: nextPw,
        },
      });
      document.getElementById('pw-current').value = '';
      document.getElementById('pw-next').value = '';
      document.getElementById('pw-next-confirm').value = '';
      setBanner(t('changePassword'), 'ok');
      void runHealthCheck();
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-logout').addEventListener('click', async () => {
    if (accountOpInFlight) return;
    accountOpInFlight = true;
    setAccountButtonsDisabled(true);
    try {
      const res = await api('/api/panel/account/logout', {
        method: 'POST',
        body: { server: document.getElementById('cfg-server').value.trim() },
      });
      clearSensitiveAccountState();
      const syncWarn = res?.data?.agentSyncWarning || res?.agentSyncWarning;
      setBanner(syncWarn ? `${t('logout')}: ${syncWarn}` : t('logout'), syncWarn ? 'warn' : 'ok');
      await refreshState(true);
      await runHealthCheck();
    } catch (err) {
      setBanner(err.message, 'error');
    } finally {
      accountOpInFlight = false;
      setAccountButtonsDisabled(false);
    }
  });

  // Git Sync settings tab
  document.getElementById('btn-git-save').addEventListener('click', async () => {
    const typedRepo = document.getElementById('cfg-repo').value.trim();
    const savedRepo = (hydratedGitRepo || currentState?.config?.Repo || '').trim().toLowerCase();
    if (!typedRepo || !savedRepo || typedRepo.toLowerCase() !== savedRepo) {
      setBanner(t('gitRepoMismatch'), 'warn');
      return;
    }
    try {
      await api('/api/panel/git-sync/settings', {
        method: 'POST',
        body: {
          repo: typedRepo,
          autoFetch: document.getElementById('git-autofetch').checked,
          autoPull: document.getElementById('git-autopull').checked,
          intervalMinutes: Number(document.getElementById('git-interval').value),
          sound: document.getElementById('git-sound').checked,
          flash: document.getElementById('git-flash').checked,
          notification: document.getElementById('git-notify').checked,
        },
      });
      setBanner(t('save'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-git-check').addEventListener('click', () => triggerGitAction('check'));
  document.getElementById('btn-git-update').addEventListener('click', () => triggerGitAction('update'));

  // CLI Access
  document.getElementById('btn-cli-apply-mode').addEventListener('click', async () => {
    try {
      await api('/api/panel/cli/mode', {
        method: 'POST',
        body: { mode: document.getElementById('cli-mode').value },
      });
      setBanner(t('apply'), 'ok');
      await loadCliSettings();
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-cli-issue').addEventListener('click', async () => {
    const epoch = sensitiveEpoch;
    try {
      const res = await api('/api/panel/cli/grants', {
        method: 'POST',
        body: {
          label: document.getElementById('cli-label').value.trim() || 'Agent',
          minutes: Number(document.getElementById('cli-ttl').value),
        },
      });
      if (epoch !== sensitiveEpoch) return;
      const token = res.data?.token || '';
      if (token) {
        document.getElementById('cli-token-value').textContent = token;
        document.getElementById('cli-token-box').classList.remove('hidden');
      }
      await loadCliSettings();
    } catch (err) {
      if (epoch === sensitiveEpoch) setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-cli-copy').addEventListener('click', async () => {
    const token = document.getElementById('cli-token-value').textContent;
    if (!token) return;
    await navigator.clipboard.writeText(token);
    setBanner(t('copied'), 'ok');
  });

  document.getElementById('btn-cli-refresh').addEventListener('click', () => loadCliSettings());

  // Updates
  document.getElementById('btn-update-check').addEventListener('click', async () => {
    if (activeUpdateOpId) return;
    try {
      const res = await api('/api/panel/update/check', { method: 'POST' });
      if (!activeUpdateOpId) {
        lastUpdateCheck = res.status || null;
        renderUpdate(res.status);
      }
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  let updateInstallPending = false;
  document.getElementById('btn-update-install').addEventListener('click', async () => {
    if (updateInstallPending || activeUpdateOpId) return;
    const btn = document.getElementById('btn-update-install');
    updateInstallPending = true;
    btn.disabled = true;
    try {
      const res = await api('/api/panel/update/install', { method: 'POST' });
      lastUpdateCheck = null;
      activeUpdateOpId = res.operationId || '';
      renderUpdate({
        OperationId: activeUpdateOpId,
        Stage: 'starting',
        Message: 'Starting update…',
      });
      scheduleUpdatePoll();
    } catch (err) {
      btn.disabled = false;
      setBanner(err.message, 'error');
    } finally {
      updateInstallPending = false;
    }
  });

  document.getElementById('btn-update-cancel').addEventListener('click', async () => {
    if (!activeUpdateOpId) return;
    try {
      await api('/api/panel/update/cancel', {
        method: 'POST',
        body: { operationId: activeUpdateOpId },
      });
      await refreshUpdateStatus();
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });
}

wireEvents();
adminTabs = initAdminTabs({
  api,
  setBanner,
  getServer: () => document.getElementById('cfg-server').value,
  getLang: () => lang,
  t,
  selectTab,
});
refreshState(false).then(() => {
  if (currentState?.initialTab) selectTab(currentState.initialTab);
  void runHealthCheck();
});
// Poll local state every 3s (without overwriting edited inputs) and tick Git countdown every 1s.
setInterval(() => void refreshState(true), 3000);
setInterval(() => {
  if (currentState) renderGitCard();
}, 1000);
