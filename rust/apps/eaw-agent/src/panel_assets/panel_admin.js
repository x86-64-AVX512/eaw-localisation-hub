const ALL_ROLES = [
  'admin',
  'senior translator',
  'translator',
  'trainee-translator',
  'translation-editor',
  'mod-contributor',
];

const AUDIT_LABELS = {
  ru: {
    'ticket-create': 'Создание тикета',
    'ticket-update': 'Изменение тикета',
    'ticket-delete': 'Удаление тикета',
    'ticket-archive': 'Архивирование тикета',
    'ticket-apply': 'Применение тикета',
    'ticket-rebase': 'Обновление базы тикета',
    'ticket-files': 'Смена файлов тикета',
    'ticket-conflict': 'Конфликт тикета',
    'comment-create': 'Создание комментария',
    'comment-reply': 'Ответ на комментарий',
    'comment-status': 'Статус комментария',
    'comment-delete': 'Удаление комментария',
    'suggestion-create': 'Создание правки',
    'suggestion-update': 'Изменение правки',
    'suggestion-reply': 'Ответ на правку',
    'suggestion-accept': 'Принятие правки',
    'suggestion-revert': 'Отмена принятия',
    'suggestion-reject': 'Отклонение правки',
    'suggestion-delete': 'Удаление правки',
    'reservation-create': 'Создание брони',
    'reservation-delete': 'Удаление брони',
    'document-edit': 'Редактирование текста',
    'git-conflict-resolve': 'Разрешение конфликта Git',
    'personal-projection-resolve': 'Разрешение личного конфликта',
    'history-restore': 'Применение версии из истории',
    'account-invite-create': 'Создание приглашения',
    'account-invite-delete': 'Удаление приглашения',
    'account-invite-revoke': 'Отзыв приглашения',
    'account-enable': 'Включение аккаунта',
    'account-disable': 'Отключение аккаунта',
    'account-delete': 'Удаление аккаунта',
    'account-roles': 'Изменение ролей',
    'account-session-revoke': 'Отзыв сессии',
    'account-recovery-authorize': 'Разрешение нового кода',
    'account-temporary-password': 'Выдача временного пароля',
  },
  en: {},
};

const RECOVERY_NAMES = {
  ru: {
    active: 'активен',
    setup_required: 'нужно сохранить',
    pending_confirmation: 'не подтверждён',
    admin_authorization_required: 'нужно разрешение',
    issuance_authorized: 'выдача разрешена',
  },
  en: {
    active: 'active',
    setup_required: 'setup required',
    pending_confirmation: 'unconfirmed',
    admin_authorization_required: 'authorization required',
    issuance_authorized: 'authorized',
  },
};

export function initAdminTabs({ api, setBanner, getServer, getLang, t, selectTab }) {
  let adminSession = { active: false, isAdmin: false };
  let users = [];
  let selectedUserId = null;
  let auditCursor = '';
  let auditQueryBase = '';
  let adminViewEpoch = 0;

  function serverUrl() {
    return getServer().trim();
  }

  function formatLocal(iso) {
    if (!iso) return '—';
    const d = new Date(iso);
    return Number.isNaN(d.getTime()) ? String(iso) : d.toLocaleString();
  }

  function renderSessionPill() {
    const pill = document.getElementById('admin-session-pill');
    const closeBtn = document.getElementById('btn-admin-close');
    if (adminSession.active) {
      const name = adminSession.user?.displayName || '';
      const roleTag = adminSession.isAdmin ? 'admin' : 'senior translator';
      pill.textContent = `${name} (${roleTag})`;
      pill.className = 'pill pill-ok';
      closeBtn.classList.remove('hidden');
    } else {
      pill.textContent = getLang() === 'en' ? 'Locked' : 'Не подтверждена';
      pill.className = 'pill pill-muted';
      closeBtn.classList.add('hidden');
    }
    buildRoleCheckboxes('admin-invite-roles', ['translator']);
  }

  function buildRoleCheckboxes(containerId, checkedRoles) {
    const container = document.getElementById(containerId);
    const available = adminSession.isAdmin
      ? ALL_ROLES
      : ALL_ROLES.filter((r) => r !== 'admin');
    container.replaceChildren();
    for (const role of available) {
      const label = document.createElement('label');
      label.className = 'check-row';
      const input = document.createElement('input');
      input.type = 'checkbox';
      input.value = role;
      input.checked = checkedRoles.includes(role);
      const span = document.createElement('span');
      span.textContent = role;
      label.append(input, span);
      container.appendChild(label);
    }
  }

  function checkedValues(containerId) {
    return Array.from(document.querySelectorAll(`#${containerId} input[type="checkbox"]:checked`)).map(
      (el) => el.value,
    );
  }

  function clearSensitiveState() {
    adminViewEpoch += 1;
    adminSession = { active: false, isAdmin: false };
    users = [];
    selectedUserId = null;
    auditCursor = '';
    auditQueryBase = '';
    document.getElementById('admin-password').value = '';
    document.getElementById('admin-temp-pw').value = '';
    document.getElementById('backup-pass-1').value = '';
    document.getElementById('backup-pass-2').value = '';
    document.getElementById('backup-result').textContent = '';
    document.getElementById('backup-result').classList.add('hidden');
    document.getElementById('admin-users-body').replaceChildren();
    document.getElementById('admin-invites-body').replaceChildren();
    document.getElementById('admin-user-actions').classList.add('hidden');
    document.getElementById('invite-code-value').textContent = '';
    document.getElementById('invite-code-box').classList.add('hidden');
    document.getElementById('audit-body').replaceChildren();
    document.getElementById('audit-details').textContent = '';
    document.getElementById('audit-details').classList.add('hidden');
    document.getElementById('audit-count').textContent = '';
    document.getElementById('btn-audit-older').classList.add('hidden');
    renderSessionPill();
  }

  function handleAdminError(err) {
    setBanner(err.message, 'error');
    if (err.reauthRequired === true) {
      clearSensitiveState();
      selectTab('admin');
      document.getElementById('admin-password').focus();
    }
  }

  async function refreshSession() {
    const epoch = adminViewEpoch;
    try {
      const res = await api('/api/panel/admin/session');
      if (epoch !== adminViewEpoch) return;
      adminSession = res;
      renderSessionPill();
    } catch {
      if (epoch !== adminViewEpoch) return;
      adminSession = { active: false, isAdmin: false };
      renderSessionPill();
    }
  }

  function renderSelectedUser() {
    const panel = document.getElementById('admin-user-actions');
    const user = users.find((u) => u.id === selectedUserId);
    if (!user) {
      panel.classList.add('hidden');
      return;
    }
    panel.classList.remove('hidden');
    document.getElementById('admin-selected-user-label').textContent = user.displayName || user.id;
    const toggleBtn = document.getElementById('btn-user-toggle');
    toggleBtn.textContent = user.enabled
      ? getLang() === 'en'
        ? 'Disable'
        : 'Отключить'
      : getLang() === 'en'
        ? 'Enable'
        : 'Включить';
    buildRoleCheckboxes('admin-edit-roles', Array.isArray(user.roles) ? user.roles : []);
    document.getElementById('admin-temp-pw').value = '';
  }

  async function loadUsers() {
    const epoch = adminViewEpoch;
    try {
      const res = await api(`/api/panel/admin/users?server=${encodeURIComponent(serverUrl())}`);
      if (epoch !== adminViewEpoch) return;
      users = Array.isArray(res.users) ? res.users : [];
      const tbody = document.getElementById('admin-users-body');
      tbody.replaceChildren();
      const lang = getLang();
      for (const user of users) {
        const tr = document.createElement('tr');
        if (!user.enabled) tr.classList.add('disabled-row');
        if (user.id === selectedUserId) tr.classList.add('selected');
        const cells = [
          user.displayName || user.id,
          (user.roles || []).join(', '),
          user.enabled ? (lang === 'en' ? 'enabled' : 'включён') : lang === 'en' ? 'disabled' : 'отключён',
          user.temporaryPassword
            ? lang === 'en'
              ? 'temporary'
              : 'временный'
            : user.passwordSet
              ? lang === 'en'
                ? 'yes'
                : 'да'
              : lang === 'en'
                ? 'no'
                : 'нет',
          (RECOVERY_NAMES[lang] && RECOVERY_NAMES[lang][user.recoveryStatus]) || user.recoveryStatus || '—',
        ];
        for (const text of cells) {
          const td = document.createElement('td');
          td.textContent = text;
          tr.appendChild(td);
        }
        tr.addEventListener('click', () => {
          selectedUserId = user.id;
          for (const row of tbody.children) row.classList.remove('selected');
          tr.classList.add('selected');
          renderSelectedUser();
        });
        tbody.appendChild(tr);
      }
      renderSelectedUser();
    } catch (err) {
      if (epoch === adminViewEpoch) handleAdminError(err);
    }
  }

  async function loadInvites() {
    const epoch = adminViewEpoch;
    try {
      const res = await api(`/api/panel/admin/invites?server=${encodeURIComponent(serverUrl())}`);
      if (epoch !== adminViewEpoch) return;
      const invites = Array.isArray(res.invites) ? res.invites : [];
      const tbody = document.getElementById('admin-invites-body');
      tbody.replaceChildren();
      const lang = getLang();
      for (const inv of invites) {
        const tr = document.createElement('tr');
        const cells = [
          inv.status || '',
          (inv.roles || []).join(', '),
          `${inv.uses ?? 0} / ${inv.maxUses ?? 0}`,
          formatLocal(inv.expiresAt),
        ];
        for (const text of cells) {
          const td = document.createElement('td');
          td.textContent = text;
          tr.appendChild(td);
        }
        const actionTd = document.createElement('td');
        const btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'btn-danger';
        btn.textContent =
          inv.status === 'active'
            ? lang === 'en'
              ? 'Revoke'
              : 'Отозвать'
            : lang === 'en'
              ? 'Delete'
              : 'Удалить';
        btn.addEventListener('click', async () => {
          try {
            const route =
              inv.status === 'active'
                ? '/api/panel/admin/invites/revoke'
                : '/api/panel/admin/invites/delete';
            await api(route, {
              method: 'POST',
              body: { server: serverUrl(), id: inv.id },
            });
            await loadInvites();
          } catch (err) {
            handleAdminError(err);
          }
        });
        actionTd.appendChild(btn);
        tr.appendChild(actionTd);
        tbody.appendChild(tr);
      }
    } catch (err) {
      if (epoch === adminViewEpoch) handleAdminError(err);
    }
  }

  async function loadAudit(reset) {
    const epoch = adminViewEpoch;
    try {
      if (reset) {
        auditCursor = '';
        const params = new URLSearchParams({ server: serverUrl() });
        const actor = document.getElementById('audit-actor').value.trim();
        const action = document.getElementById('audit-action').value;
        const fromVal = document.getElementById('audit-from').value;
        const toVal = document.getElementById('audit-to').value;
        if (actor) params.set('actor', actor);
        if (action) params.set('action', action);
        if (fromVal) params.set('from', new Date(fromVal).toISOString());
        if (toVal) params.set('to', new Date(toVal).toISOString());
        auditQueryBase = params.toString();
      }
      const query = auditCursor
        ? `${auditQueryBase}&before=${encodeURIComponent(auditCursor)}`
        : auditQueryBase;
      const res = await api(`/api/panel/admin/audit?${query}`);
      if (epoch !== adminViewEpoch) return;
      const records = Array.isArray(res.records) ? res.records : [];
      const tbody = document.getElementById('audit-body');
      const detailsBox = document.getElementById('audit-details');
      tbody.replaceChildren();
      detailsBox.classList.add('hidden');
      const lang = getLang();
      for (const rec of records) {
        const tr = document.createElement('tr');
        const label =
          (AUDIT_LABELS[lang] && AUDIT_LABELS[lang][rec.action]) || rec.action || '';
        const target = rec.details?.title || rec.target || '';
        for (const text of [formatLocal(rec.at), rec.actor || '', label, rec.outcome || '', target]) {
          const td = document.createElement('td');
          td.textContent = text;
          tr.appendChild(td);
        }
        tr.addEventListener('click', () => {
          for (const row of tbody.children) row.classList.remove('selected');
          tr.classList.add('selected');
          detailsBox.textContent =
            `actorId: ${rec.actorId || ''}\ntarget: ${rec.target || ''}\noperationId: ${rec.operationId || ''}\n` +
            JSON.stringify(rec.details || {}, null, 2);
          detailsBox.classList.remove('hidden');
        });
        tbody.appendChild(tr);
      }
      auditCursor = res.nextCursor || '';
      document.getElementById('btn-audit-older').classList.toggle('hidden', !auditCursor);
      document.getElementById('audit-count').textContent =
        lang === 'en' ? `Records: ${records.length}` : `Записей: ${records.length}`;
    } catch (err) {
      if (epoch === adminViewEpoch) handleAdminError(err);
    }
  }

  async function refreshBackupStatus() {
    const epoch = adminViewEpoch;
    try {
      const res = await api(
        `/api/panel/admin/backup/status?server=${encodeURIComponent(serverUrl())}`,
      );
      if (epoch !== adminViewEpoch) return;
      const lang = getLang();
      const tokEl = document.getElementById('backup-token-state');
      const passEl = document.getElementById('backup-passphrase-state');
      tokEl.textContent = res.hasBackupToken
        ? lang === 'en'
          ? 'BackupToken: stored in Credential Manager'
          : 'BackupToken: сохранён в Credential Manager'
        : lang === 'en'
          ? 'BackupToken: will be issued automatically on run/schedule'
          : 'BackupToken: будет выдан автоматически при запуске';
      tokEl.className = `status-cell ${res.hasBackupToken ? 'tone-ok' : 'tone-warn'}`;

      passEl.textContent = res.hasPassphrase
        ? lang === 'en'
          ? 'Backup passphrase: stored'
          : 'Пароль шифрования: сохранён'
        : lang === 'en'
          ? 'Backup passphrase: missing (set below first)'
          : 'Пароль шифрования: отсутствует (задайте ниже)';
      passEl.className = `status-cell ${res.hasPassphrase ? 'tone-ok' : 'tone-error'}`;

      const destInput = document.getElementById('backup-dest');
      if (!destInput.value && res.defaultDestination) {
        destInput.value = res.defaultDestination;
      }
    } catch (err) {
      if (epoch === adminViewEpoch) setBanner(err.message, 'error');
    }
  }

  // Wire buttons
  document.getElementById('btn-admin-open').addEventListener('click', async () => {
    const epoch = adminViewEpoch;
    const pwInput = document.getElementById('admin-password');
    try {
      const opened = await api('/api/panel/admin/session/open', {
        method: 'POST',
        body: { server: serverUrl(), password: pwInput.value },
      });
      if (epoch !== adminViewEpoch) return;
      adminViewEpoch += 1;
      const newEpoch = adminViewEpoch;
      adminSession = opened;
      pwInput.value = '';
      renderSessionPill();
      setBanner(
        getLang() === 'en' ? 'Management session opened.' : 'Сессия управления открыта.',
        'ok',
      );
      await loadUsers();
      if (newEpoch !== adminViewEpoch) return;
      await loadInvites();
    } catch (err) {
      if (epoch === adminViewEpoch) setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-admin-close').addEventListener('click', async () => {
    try {
      await api('/api/panel/admin/session/close', { method: 'POST' });
      clearSensitiveState();
      setBanner(
        getLang() === 'en' ? 'Management session closed.' : 'Сессия управления завершена.',
        'ok',
      );
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-admin-refresh-users').addEventListener('click', () => void loadUsers());
  document.getElementById('btn-admin-refresh-invites').addEventListener('click', () => void loadInvites());

  document.getElementById('btn-user-toggle').addEventListener('click', async () => {
    const user = users.find((u) => u.id === selectedUserId);
    if (!user) return;
    try {
      await api('/api/panel/admin/users/toggle', {
        method: 'POST',
        body: { server: serverUrl(), id: user.id, enable: !user.enabled },
      });
      await loadUsers();
    } catch (err) {
      handleAdminError(err);
    }
  });

  document.getElementById('btn-user-save-roles').addEventListener('click', async () => {
    if (!selectedUserId) return;
    const roles = checkedValues('admin-edit-roles');
    try {
      await api('/api/panel/admin/users/roles', {
        method: 'POST',
        body: { server: serverUrl(), id: selectedUserId, roles },
      });
      setBanner(t('save'), 'ok');
      await loadUsers();
    } catch (err) {
      handleAdminError(err);
    }
  });

  document.getElementById('btn-user-recovery').addEventListener('click', async () => {
    if (!selectedUserId) return;
    try {
      await api('/api/panel/admin/users/recovery-authorize', {
        method: 'POST',
        body: { server: serverUrl(), id: selectedUserId },
      });
      setBanner(
        getLang() === 'en'
          ? 'Recovery code re-issuance authorized.'
          : 'Выдача нового кода восстановления разрешена.',
        'ok',
      );
      await loadUsers();
    } catch (err) {
      handleAdminError(err);
    }
  });

  document.getElementById('btn-gen-temp-pw').addEventListener('click', () => {
    const bytes = new Uint8Array(24);
    crypto.getRandomValues(bytes);
    const b64 = btoa(String.fromCharCode(...bytes))
      .replace(/=+$/, '')
      .replace(/\+/g, '-')
      .replace(/\//g, '_');
    document.getElementById('admin-temp-pw').value = b64;
  });

  document.getElementById('btn-set-temp-pw').addEventListener('click', async () => {
    if (!selectedUserId) return;
    const temporaryPassword = document.getElementById('admin-temp-pw').value;
    try {
      await api('/api/panel/admin/users/temporary-password', {
        method: 'POST',
        body: { server: serverUrl(), id: selectedUserId, temporaryPassword },
      });
      setBanner(
        getLang() === 'en'
          ? 'Temporary password set; user must change it after signing in.'
          : 'Временный пароль установлен; пользователь обязан сменить его после входа.',
        'ok',
      );
      await loadUsers();
    } catch (err) {
      handleAdminError(err);
    }
  });

  document.getElementById('btn-user-delete').addEventListener('click', async () => {
    const user = users.find((u) => u.id === selectedUserId);
    if (!user) return;
    const promptText =
      getLang() === 'en'
        ? `Permanently delete account "${user.displayName}"?`
        : `БЕЗВОЗВРАТНО удалить аккаунт «${user.displayName}»?`;
    if (!confirm(promptText)) return;
    try {
      await api('/api/panel/admin/users/delete', {
        method: 'POST',
        body: { server: serverUrl(), id: user.id },
      });
      selectedUserId = null;
      await loadUsers();
    } catch (err) {
      handleAdminError(err);
    }
  });

  document.getElementById('btn-invite-create').addEventListener('click', async () => {
    const epoch = adminViewEpoch;
    const roles = checkedValues('admin-invite-roles');
    const maxUses = Number(document.getElementById('invite-max-uses').value) || 1;
    const expiresInHours = Number(document.getElementById('invite-hours').value) || 72;
    try {
      const res = await api('/api/panel/admin/invites', {
        method: 'POST',
        body: { server: serverUrl(), roles, maxUses, expiresInHours },
      });
      if (epoch !== adminViewEpoch) return;
      if (res.code) {
        document.getElementById('invite-code-value').textContent = res.code;
        document.getElementById('invite-code-box').classList.remove('hidden');
      }
      await loadInvites();
    } catch (err) {
      if (epoch === adminViewEpoch) handleAdminError(err);
    }
  });

  document.getElementById('btn-invite-copy').addEventListener('click', async () => {
    const code = document.getElementById('invite-code-value').textContent;
    if (!code) return;
    await navigator.clipboard.writeText(code);
    setBanner(t('copied'), 'ok');
  });

  document.getElementById('btn-audit-load').addEventListener('click', () => void loadAudit(true));
  document.getElementById('btn-audit-older').addEventListener('click', () => void loadAudit(false));

  document.getElementById('btn-backup-refresh').addEventListener('click', () => void refreshBackupStatus());
  document.getElementById('btn-backup-pick-dest').addEventListener('click', async () => {
    try {
      const res = await api('/api/panel/pick-repo', {
        method: 'POST',
        body: { initial: document.getElementById('backup-dest').value.trim(), purpose: 'backup' },
      });
      if (res.path) document.getElementById('backup-dest').value = res.path;
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-backup-save-pass').addEventListener('click', async () => {
    const p1 = document.getElementById('backup-pass-1').value;
    const p2 = document.getElementById('backup-pass-2').value;
    if (p1 !== p2) {
      setBanner(t('passwordMismatch'), 'error');
      return;
    }
    try {
      await api('/api/panel/admin/backup/passphrase', {
        method: 'POST',
        body: { passphrase: p1 },
      });
      document.getElementById('backup-pass-1').value = '';
      document.getElementById('backup-pass-2').value = '';
      setBanner(t('save'), 'ok');
      await refreshBackupStatus();
    } catch (err) {
      setBanner(err.message, 'error');
    }
  });

  document.getElementById('btn-backup-run').addEventListener('click', async () => {
    const epoch = adminViewEpoch;
    const btn = document.getElementById('btn-backup-run');
    const outBox = document.getElementById('backup-result');
    btn.disabled = true;
    try {
      const res = await api('/api/panel/admin/backup/run', {
        method: 'POST',
        body: {
          server: serverUrl(),
          destination: document.getElementById('backup-dest').value.trim(),
          keep: Number(document.getElementById('backup-keep').value) || 14,
        },
      });
      if (epoch !== adminViewEpoch) return;
      outBox.textContent = JSON.stringify(res, null, 2);
      outBox.classList.remove('hidden');
      setBanner(res.backup ? `Backup: ${res.backup}` : 'Backup complete', 'ok');
      await refreshBackupStatus();
    } catch (err) {
      if (epoch === adminViewEpoch) handleAdminError(err);
    } finally {
      btn.disabled = false;
    }
  });

  document.getElementById('btn-backup-schedule').addEventListener('click', async () => {
    const epoch = adminViewEpoch;
    const btn = document.getElementById('btn-backup-schedule');
    btn.disabled = true;
    try {
      const res = await api('/api/panel/admin/backup/schedule', {
        method: 'POST',
        body: {
          server: serverUrl(),
          at: document.getElementById('backup-at').value.trim() || '03:00:00',
          destination: document.getElementById('backup-dest').value.trim(),
          keep: Number(document.getElementById('backup-keep').value) || 14,
        },
      });
      if (epoch !== adminViewEpoch) return;
      setBanner(res.message || 'Scheduled', 'ok');
      await refreshBackupStatus();
    } catch (err) {
      if (epoch === adminViewEpoch) handleAdminError(err);
    } finally {
      btn.disabled = false;
    }
  });

  renderSessionPill();
  return {
    onTabSelected(name) {
      if (name === 'admin') void refreshSession();
      if (name === 'backups') void refreshBackupStatus();
    },
    clearSensitiveState,
  };
}
