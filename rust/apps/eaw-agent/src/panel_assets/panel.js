const I18N = {
  ru: {
    langLabel: 'Язык',
    langAuto: 'Авто',
    tabAgent: 'Agent и настройки',
    tabAccount: 'Аккаунт',
    tabGit: 'Git-синхронизация',
    tabCli: 'Доступ CLI',
    tabUpdates: 'Обновления',
    agentSettingsHeading: 'Настройки Desktop Agent',
    serverUrl: 'Сервер Hub',
    repoPath: 'Репозиторий EaW',
    browse: 'Обзор…',
    displayName: 'Имя пользователя',
    cursorColor: 'Цвет курсора',
    autostartLabel: 'Запускать Agent автоматически при входе в Windows',
    keepTrayLabel: 'Оставлять в области уведомлений (трее)',
    saveConfig: 'Сохранить настройки',
    startAgent: 'Запустить Agent',
    stopAgent: 'Остановить Agent',
    openReview: 'Открыть Review',
    diagnosticsHeading: 'Состояние и инструменты',
    agentStateLabel: 'Desktop Agent',
    codexStateLabel: 'Codex CLI',
    refresh: 'Обновить',
    installCodex: 'Установить Codex CLI',
    showLogs: 'Показать логи',
    accountHeading: 'Учётная запись Hub',
    password: 'Пароль',
    inviteOrRecovery: 'Код приглашения / восстановления',
    login: 'Войти',
    redeemInvite: 'Регистрация по приглашению',
    recoverPassword: 'Восстановить пароль',
    checkAccount: 'Проверить вход',
    logout: 'Выйти',
    recoveryPrompt: 'Сохраните одноразовый код восстановления в надёжном месте и подтвердите:',
    copy: 'Скопировать',
    confirmRecovery: 'Подтвердить сохранение',
    discardRecovery: 'Отменить код',
    changePasswordHeading: 'Смена пароля',
    currentPassword: 'Текущий пароль',
    newPassword: 'Новый пароль',
    changePassword: 'Сменить пароль',
    gitSyncHeading: 'Git-синхронизация репозитория',
    gitCheckNow: 'Проверить коммиты',
    gitUpdateNow: 'Обновить ветку (fast-forward)',
    gitSyncSettingsHeading: 'Параметры автосинхронизации',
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
    agentRunning: 'Agent работает',
    agentStopped: 'Agent остановлен',
    agentOther: 'Запущен из другой установки',
    codexInstalled: 'Установлен',
    codexMissing: 'Не найден',
    revoke: 'Отозвать',
    noGrants: 'Активных токенов CLI нет.',
    cliNeedsAgent: 'Запустите Desktop Agent, чтобы управлять доступом CLI.',
    accountSignedOut: 'Токен входа для выбранного сервера не сохранён.',
    accountHasToken: 'Токен входа сохранён в Windows Credential Manager. Нажмите «Проверить вход» для сверки с сервером.',
    updateIdle: 'Нажмите «Проверить обновления», чтобы сверить версию с GitHub Releases.',
    copied: 'Скопировано в буфер обмена.',
  },
  en: {
    langLabel: 'Language',
    langAuto: 'Auto',
    tabAgent: 'Agent & Settings',
    tabAccount: 'Account',
    tabGit: 'Git Sync',
    tabCli: 'CLI Access',
    tabUpdates: 'Updates',
    agentSettingsHeading: 'Desktop Agent Settings',
    serverUrl: 'Hub Server',
    repoPath: 'EaW Repository',
    browse: 'Browse…',
    displayName: 'Display name',
    cursorColor: 'Cursor color',
    autostartLabel: 'Start Agent automatically on Windows sign-in',
    keepTrayLabel: 'Keep running in the notification area (tray)',
    saveConfig: 'Save settings',
    startAgent: 'Start Agent',
    stopAgent: 'Stop Agent',
    openReview: 'Open Review',
    diagnosticsHeading: 'Status & Tools',
    agentStateLabel: 'Desktop Agent',
    codexStateLabel: 'Codex CLI',
    refresh: 'Refresh',
    installCodex: 'Install Codex CLI',
    showLogs: 'Show logs',
    accountHeading: 'Hub Account',
    password: 'Password',
    inviteOrRecovery: 'Invite / recovery code',
    login: 'Sign in',
    redeemInvite: 'Register with invite',
    recoverPassword: 'Recover password',
    checkAccount: 'Verify sign-in',
    logout: 'Sign out',
    recoveryPrompt: 'Save this one-time recovery code in a safe place and confirm:',
    copy: 'Copy',
    confirmRecovery: 'Confirm saved',
    discardRecovery: 'Discard code',
    changePasswordHeading: 'Change Password',
    currentPassword: 'Current password',
    newPassword: 'New password',
    changePassword: 'Change password',
    gitSyncHeading: 'Repository Git Sync',
    gitCheckNow: 'Check commits',
    gitUpdateNow: 'Update branch (fast-forward)',
    gitSyncSettingsHeading: 'Automatic Sync Settings',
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
    agentRunning: 'Agent running',
    agentStopped: 'Agent stopped',
    agentOther: 'Running from another installation',
    codexInstalled: 'Installed',
    codexMissing: 'Not found',
    revoke: 'Revoke',
    noGrants: 'No active CLI grants.',
    cliNeedsAgent: 'Start Desktop Agent to manage CLI access.',
    accountSignedOut: 'No saved sign-in token for this server.',
    accountHasToken: 'Sign-in token stored in Windows Credential Manager. Click "Verify sign-in" to confirm with the server.',
    updateIdle: 'Click "Check for updates" to query GitHub Releases.',
    copied: 'Copied to clipboard.',
  },
};

const hashParams = new URLSearchParams(location.hash.slice(1));
const TOKEN = hashParams.get('token') ?? '';
if (TOKEN) {
  history.replaceState(null, '', location.pathname);
}

let lang = 'ru';
let currentState = null;
let pendingRecoveryCode = '';
let activeUpdateOpId = '';
let updatePollTimer = null;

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
    throw new Error(String(msg));
  }
  return data;
}

function selectTab(name) {
  for (const tab of document.querySelectorAll('.tab')) {
    tab.classList.toggle('active', tab.dataset.tab === name);
  }
  for (const panel of document.querySelectorAll('.panel')) {
    panel.classList.toggle('active', panel.id === `tab-${name}`);
  }
  if (name === 'cli') void loadCliSettings();
  if (name === 'updates') void refreshUpdateStatus();
}

function renderState(state) {
  currentState = state;
  lang = state.language === 'en' ? 'en' : 'ru';
  applyI18n();

  document.getElementById('app-version').textContent = `v${state.version} · EHSP ${state.protocol}`;
  document.getElementById('language-select').value = state.languagePreference || 'auto';

  const pill = document.getElementById('agent-pill');
  const diagAgent = document.getElementById('diag-agent');
  if (state.agent.running) {
    pill.textContent = `${t('agentRunning')} (PID ${state.agent.pid})`;
    pill.className = 'pill pill-ok';
    diagAgent.textContent = `${state.agent.origin || ''} · ${state.agent.workspace || ''} · ${state.agent.repository || ''}`;
  } else if (state.agent.otherInstallation) {
    pill.textContent = t('agentOther');
    pill.className = 'pill pill-warn';
    diagAgent.textContent = t('agentOther');
  } else {
    pill.textContent = t('agentStopped');
    pill.className = 'pill pill-muted';
    diagAgent.textContent = t('agentStopped');
  }

  document.getElementById('btn-agent-start').disabled = state.agent.running || state.agent.otherInstallation;
  document.getElementById('btn-agent-stop').disabled = !state.agent.running;

  const diagCodex = document.getElementById('diag-codex');
  diagCodex.textContent = state.codex.installed
    ? `${t('codexInstalled')}: ${state.codex.path}`
    : t('codexMissing');

  const cfg = state.config || {};
  document.getElementById('cfg-server').value = cfg.Server || 'wss://eawhub.mooo.com:10443';
  document.getElementById('cfg-repo').value = cfg.Repo || '';
  document.getElementById('cfg-user').value = cfg.User || '';
  const color = /^#[0-9a-fA-F]{6}$/.test(cfg.Color || '') ? cfg.Color : '#6aa9ff';
  document.getElementById('cfg-color').value = color;
  document.getElementById('cfg-color-picker').value = color;
  document.getElementById('cfg-autostart').checked = Boolean(state.autostart?.enabled);
  const keepTray = document.getElementById('cfg-keep-tray');
  keepTray.checked = Boolean(cfg.KeepInTray);
  keepTray.disabled = Boolean(state.nativeTray);

  if (!document.getElementById('acc-name').value && cfg.User) {
    document.getElementById('acc-name').value = cfg.User;
  }
  const accSummary = document.getElementById('account-summary');
  if (!accSummary.dataset.verified) {
    accSummary.textContent = state.account?.hasStoredToken
      ? t('accountHasToken')
      : t('accountSignedOut');
  }

  renderGitSync(state.gitSync);
  if (state.update) renderUpdate(state.update);
}

function renderGitSync(gitSync) {
  const settings = gitSync?.settings || {};
  document.getElementById('git-autofetch').checked = Boolean(settings.autoFetch);
  document.getElementById('git-autopull').checked = Boolean(settings.autoPull);
  document.getElementById('git-sound').checked = settings.sound !== false;
  document.getElementById('git-flash').checked = settings.flash !== false;
  document.getElementById('git-notify').checked = settings.notification !== false;
  document.getElementById('git-interval').value = String(settings.intervalMinutes || 5);

  const box = document.getElementById('git-sync-status');
  const st = gitSync?.status;
  if (!st) {
    box.textContent = currentState?.agent?.running
      ? '—'
      : t('agentStopped');
    return;
  }
  const parts = [];
  if (st.branch) parts.push(`Branch: ${st.branch}`);
  if (st.stage) parts.push(`Stage: ${st.stage}`);
  if (typeof st.behind === 'number') parts.push(`Behind: ${st.behind}`);
  if (st.message) parts.push(st.message);
  box.textContent = parts.join(' · ') || '—';
}

function renderUpdate(record) {
  const box = document.getElementById('update-summary');
  const progressWrap = document.getElementById('update-progress-wrap');
  const progressFill = document.getElementById('update-progress-fill');
  const progressText = document.getElementById('update-progress-text');
  const cancelBtn = document.getElementById('btn-update-cancel');

  if (!record || !record.Stage) {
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

  if (!inProgress && updatePollTimer) {
    clearInterval(updatePollTimer);
    updatePollTimer = null;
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
  try {
    const query = activeUpdateOpId ? `?operationId=${encodeURIComponent(activeUpdateOpId)}` : '';
    const res = await api(`/api/panel/update/status${query}`);
    renderUpdate(res.status || res.operationError || null);
  } catch (err) {
    setBanner(err.message, 'error');
  }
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
      await api('/api/panel/config', { method: 'POST', body: currentConfigPayload() });
      setBanner(t('saveConfig'), 'ok');
      await refreshState(true);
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

  document.getElementById('btn-refresh-state').addEventListener('click', () => refreshState(false));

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

  // Account actions
  function showAccountUser(res) {
    const box = document.getElementById('account-summary');
    box.dataset.verified = '1';
    const user = res.user || {};
    const roles = Array.isArray(user.roles) ? user.roles.join(', ') : '';
    box.textContent = `${user.displayName || ''} (${roles || 'user'})`;
    if (user.displayName) {
      document.getElementById('cfg-user').value = user.displayName;
      document.getElementById('acc-name').value = user.displayName;
    }
    if (res.recoveryCode) {
      pendingRecoveryCode = res.recoveryCode;
      document.getElementById('recovery-code-value').textContent = pendingRecoveryCode;
      document.getElementById('recovery-box').classList.remove('hidden');
    }
  }

  document.getElementById('btn-check-me').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/account/me', {
        method: 'POST',
        body: { server: document.getElementById('cfg-server').value.trim() },
      });
      showAccountUser(res);
      setBanner('', 'ok');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-login').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/account/login', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          displayName: document.getElementById('acc-name').value.trim(),
          password: document.getElementById('acc-password').value,
        },
      });
      document.getElementById('acc-password').value = '';
      showAccountUser(res);
      setBanner(t('login'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-redeem').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/account/redeem', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          inviteCode: document.getElementById('acc-code').value.trim(),
          displayName: document.getElementById('acc-name').value.trim(),
          password: document.getElementById('acc-password').value,
        },
      });
      document.getElementById('acc-password').value = '';
      document.getElementById('acc-code').value = '';
      showAccountUser(res);
      setBanner(t('redeemInvite'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-recover-password').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/account/password/recover', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          displayName: document.getElementById('acc-name').value.trim(),
          recoveryCode: document.getElementById('acc-code').value.trim(),
          newPassword: document.getElementById('acc-password').value,
        },
      });
      document.getElementById('acc-password').value = '';
      document.getElementById('acc-code').value = '';
      showAccountUser(res);
      setBanner(t('recoverPassword'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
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
      document.getElementById('recovery-box').classList.add('hidden');
      setBanner(t('discardRecovery'), 'warn');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-change-password').addEventListener('click', async () => {
    try {
      await api('/api/panel/account/password/change', {
        method: 'POST',
        body: {
          server: document.getElementById('cfg-server').value.trim(),
          currentPassword: document.getElementById('pw-current').value,
          newPassword: document.getElementById('pw-next').value,
        },
      });
      document.getElementById('pw-current').value = '';
      document.getElementById('pw-next').value = '';
      setBanner(t('changePassword'), 'ok');
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-logout').addEventListener('click', async () => {
    try {
      await api('/api/panel/account/logout', {
        method: 'POST',
        body: { server: document.getElementById('cfg-server').value.trim() },
      });
      delete document.getElementById('account-summary').dataset.verified;
      setBanner(t('logout'), 'ok');
      await refreshState(true);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  // Git Sync
  document.getElementById('btn-git-save').addEventListener('click', async () => {
    try {
      await api('/api/panel/git-sync/settings', {
        method: 'POST',
        body: {
          repo: document.getElementById('cfg-repo').value.trim(),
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

  document.getElementById('btn-git-check').addEventListener('click', async () => {
    try {
      await api('/api/panel/git-sync/action', {
        method: 'POST',
        body: { repo: document.getElementById('cfg-repo').value.trim(), action: 'check' },
      });
      setBanner(t('gitCheckNow'), 'ok');
      setTimeout(() => refreshState(true), 800);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-git-update').addEventListener('click', async () => {
    try {
      await api('/api/panel/git-sync/action', {
        method: 'POST',
        body: { repo: document.getElementById('cfg-repo').value.trim(), action: 'update' },
      });
      setBanner(t('gitUpdateNow'), 'ok');
      setTimeout(() => refreshState(true), 1000);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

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
    try {
      const res = await api('/api/panel/cli/grants', {
        method: 'POST',
        body: {
          label: document.getElementById('cli-label').value.trim() || 'Agent',
          ttlMinutes: Number(document.getElementById('cli-ttl').value),
        },
      });
      const token = res.data?.token || '';
      if (token) {
        document.getElementById('cli-token-value').textContent = token;
        document.getElementById('cli-token-box').classList.remove('hidden');
      }
      await loadCliSettings();
    } catch (err) {
      setBanner(err.message, 'error');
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
    try {
      const res = await api('/api/panel/update/check', { method: 'POST' });
      renderUpdate(res.status);
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-update-install').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/update/install', { method: 'POST' });
      activeUpdateOpId = res.operationId || '';
      renderUpdate({ Stage: 'starting', Message: 'Starting update…' });
      if (updatePollTimer) clearInterval(updatePollTimer);
      updatePollTimer = setInterval(() => void refreshUpdateStatus(), 600);
    } catch (err) {
      setBanner(err.message, 'error');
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
refreshState(false).then(() => {
  if (currentState?.initialTab) selectTab(currentState.initialTab);
});
setInterval(() => void refreshState(true), 4000);
