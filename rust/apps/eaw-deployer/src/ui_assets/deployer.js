const I18N = {
  ru: {
    title: 'Развёртывание серверной части EaW Hub',
    subtitle: 'Локальная версия: {version}. Пароль и парольная фраза SSH-ключа не сохраняются.',
    langLabel: 'Язык',
    langAuto: 'Авто',
    portLabel: 'SSH-порт',
    userLabel: 'Пользователь',
    rootLabel: 'Каталог на VPS',
    passwordLabel: 'Пароль',
    keyLabel: 'SSH-ключ (необяз.)',
    passphraseLabel: 'Пароль ключа',
    browse: 'Обзор…',
    preferOfflineLabel: 'Предпочитать оффлайн-сборку Docker (preferOffline)',
    inspectBtn: 'Проверить VPS',
    deployBtn: 'Развернуть {version}',
    diagnoseBtn: 'Диагностика VPS',
    clearLogBtn: 'Очистить лог',
    logHeading: 'Журнал операций',
    statusIdle: 'Готово',
    statusRunning: 'Выполняется…',
    statusReady: 'Готово к проверке подключения.',
    statusInspecting: 'Проверка VPS…',
    statusDeploying: 'Развёртывание…',
    statusDiagnosing: 'Диагностика VPS…',
    statusInspectDone: 'Проверка VPS завершена.',
    statusDiagnoseDone: 'Диагностика VPS завершена.',
    statusDeployed: 'Сервер обновлён до {version}.',
    statusFailed: 'Операция завершилась с ошибкой.',
    fpNotChecked: 'SSH-отпечаток ещё не проверен. Нажмите «Проверить VPS».',
    fpSaved: 'Сохранённый отпечаток: {fp}',
    fpVerified: 'Проверен: {fp} | сервер: {remote}',
    fpChangedHint: 'Хост или порт изменены — проверьте VPS повторно перед развёртыванием.',
    inspectConfirmTitle: 'Подтвердите SSH-отпечаток сервера',
    inspectConfirmBody: 'VPS сообщает версию {remote} (локальная версия: {local}).\nSSH-отпечаток: {fp}\n\nДоверять этому серверу?',
    trustAccept: 'Доверять этому серверу',
    trustReject: 'Отклонить',
    deployConfirmTitle: 'Подтверждение развёртывания',
    deployConfirmBody: 'Обновить сервер до {version}?\n\nDeployer создаст резервную копию кода и образа Docker, проверит SHA-256 и откатится при неудачной проверке /health.',
    deployConfirmYes: 'Начать развёртывание',
    cancel: 'Отмена',
    trustedLog: 'VPS подтверждён. Сервер: {remote}; локально: {local}.',
    deployedLog: 'Развёрнута версия {version}. Проверка здоровья пройдена.',
    skippedEvents: 'Пропущено {count} событий журнала (буфер переполнен).',
    errorPrefix: 'ОШИБКА: ',
  },
  en: {
    title: 'EaW Hub Server Deployer',
    subtitle: 'Local version: {version}. SSH password and key passphrase are never saved.',
    langLabel: 'Language',
    langAuto: 'Auto',
    portLabel: 'SSH port',
    userLabel: 'Username',
    rootLabel: 'Remote path',
    passwordLabel: 'Password',
    keyLabel: 'SSH key (optional)',
    passphraseLabel: 'Key passphrase',
    browse: 'Browse…',
    preferOfflineLabel: 'Prefer offline Docker build (preferOffline)',
    inspectBtn: 'Inspect VPS',
    deployBtn: 'Deploy {version}',
    diagnoseBtn: 'Diagnose VPS',
    clearLogBtn: 'Clear log',
    logHeading: 'Operation Log',
    statusIdle: 'Idle',
    statusRunning: 'Running…',
    statusReady: 'Ready to inspect connection.',
    statusInspecting: 'Inspecting VPS…',
    statusDeploying: 'Deploying…',
    statusDiagnosing: 'Diagnosing VPS…',
    statusInspectDone: 'VPS inspection completed.',
    statusDiagnoseDone: 'VPS diagnosis completed.',
    statusDeployed: 'Server updated to {version}.',
    statusFailed: 'Operation failed.',
    fpNotChecked: 'SSH fingerprint not verified yet. Click "Inspect VPS".',
    fpSaved: 'Saved fingerprint: {fp}',
    fpVerified: 'Verified: {fp} | server: {remote}',
    fpChangedHint: 'Host or port changed — inspect VPS again before deploying.',
    inspectConfirmTitle: 'Confirm server SSH fingerprint',
    inspectConfirmBody: 'VPS reports version {remote} (local version: {local}).\nSSH fingerprint: {fp}\n\nTrust this server?',
    trustAccept: 'Trust this server',
    trustReject: 'Reject',
    deployConfirmTitle: 'Confirm deployment',
    deployConfirmBody: 'Update server to {version}?\n\nDeployer backs up code and Docker image, verifies SHA-256, and rolls back if /health fails.',
    deployConfirmYes: 'Start deployment',
    cancel: 'Cancel',
    trustedLog: 'VPS confirmed. Server: {remote}; local: {local}.',
    deployedLog: 'Deployed version {version}. Health check passed.',
    skippedEvents: 'Skipped {count} log event(s) (ring buffer overflow).',
    errorPrefix: 'ERROR: ',
  },
};

const hashParams = new URLSearchParams(location.hash.slice(1));
const TOKEN = hashParams.get('token') ?? '';
if (TOKEN) {
  history.replaceState(null, '', location.pathname);
}

let lang = 'ru';
let localVersion = '';
let trustedFingerprint = '';
let trustedHost = '';
let trustedPort = 22;
let lastRemoteVersion = '';
let pendingInspection = null;
let running = false;
let lastSeq = 0;
let pollTimer = null;
let pollEpoch = 0;
let pollInFlight = false;
let pollPending = false;

function t(key, vars = {}) {
  let raw = (I18N[lang] && I18N[lang][key]) || I18N.ru[key] || key;
  for (const [k, v] of Object.entries(vars)) {
    raw = raw.replaceAll(`{${k}}`, String(v ?? ''));
  }
  return raw;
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

function formatTime(ms) {
  const d = ms ? new Date(ms) : new Date();
  const p = (n) => String(n).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

function appendLog(line, atMs) {
  if (!line) return;
  const box = document.getElementById('log-box');
  box.textContent += `[${formatTime(atMs)}] ${line}\n`;
  box.scrollTop = box.scrollHeight;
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
    const msg = (data && (data.error || data.message)) || `HTTP ${response.status}`;
    throw new Error(String(msg));
  }
  return data;
}

function endpointMatchesTrusted() {
  if (!trustedFingerprint) return false;
  const host = document.getElementById('fld-host').value.trim();
  const port = Number(document.getElementById('fld-port').value) || 22;
  return host === trustedHost && port === trustedPort;
}

function renderButtonsAndFingerprint() {
  const pill = document.getElementById('status-pill');
  pill.textContent = running ? t('statusRunning') : t('statusIdle');
  pill.className = `pill ${running ? 'pill-warn' : 'pill-ok'}`;

  const matched = endpointMatchesTrusted();
  document.getElementById('btn-inspect').disabled = running;
  document.getElementById('btn-deploy').disabled = running || !matched;
  document.getElementById('btn-diagnose').disabled = running || !matched;

  const fpBox = document.getElementById('fingerprint-box');
  if (!trustedFingerprint) {
    fpBox.textContent = t('fpNotChecked');
  } else if (!matched) {
    fpBox.textContent = `${t('fpSaved', { fp: trustedFingerprint })}\n${t('fpChangedHint')}`;
  } else if (lastRemoteVersion) {
    fpBox.textContent = t('fpVerified', { fp: trustedFingerprint, remote: lastRemoteVersion });
  } else {
    fpBox.textContent = t('fpSaved', { fp: trustedFingerprint });
  }

  const confirmBox = document.getElementById('inspect-confirm');
  if (pendingInspection) {
    document.getElementById('inspect-confirm-body').textContent = t('inspectConfirmBody', {
      remote: pendingInspection.remoteVersion,
      local: pendingInspection.localVersion,
      fp: pendingInspection.fingerprint,
    });
    confirmBox.classList.remove('hidden');
  } else {
    confirmBox.classList.add('hidden');
  }
}

function applyI18n() {
  document.documentElement.lang = lang;
  for (const el of document.querySelectorAll('[data-i18n]')) {
    const key = el.getAttribute('data-i18n');
    if (key) el.textContent = t(key);
  }
  document.getElementById('subtitle').textContent = t('subtitle', { version: localVersion });
  document.getElementById('btn-deploy').textContent = t('deployBtn', { version: localVersion });
  document.getElementById('deploy-confirm-body').textContent = t('deployConfirmBody', {
    version: localVersion,
  });
  renderButtonsAndFingerprint();
}

function collectPayload() {
  return {
    host: document.getElementById('fld-host').value.trim(),
    port: Number(document.getElementById('fld-port').value) || 22,
    username: document.getElementById('fld-user').value.trim(),
    remoteRoot: document.getElementById('fld-root').value.trim(),
    password: document.getElementById('fld-password').value,
    privateKeyPath: document.getElementById('fld-key').value.trim(),
    privateKeyPassphrase: document.getElementById('fld-passphrase').value,
    hostFingerprint: endpointMatchesTrusted() ? trustedFingerprint : '',
    preferOffline: document.getElementById('fld-prefer-offline').checked,
  };
}

function handleEvent(rec) {
  const d = rec.detail || {};
  switch (rec.event) {
    case 'started': {
      const label =
        d.action === 'deploy'
          ? t('statusDeploying')
          : d.action === 'diagnose'
            ? t('statusDiagnosing')
            : t('statusInspecting');
      document.getElementById('status-line').textContent = label;
      appendLog(label, rec.atMs);
      break;
    }
    case 'progress':
      appendLog(d.message || '', rec.atMs);
      break;
    case 'remote':
      appendLog(`VPS: ${d.line || ''}`, rec.atMs);
      break;
    case 'inspection':
      appendLog(`SSH: ${d.fingerprint || ''} | VPS: ${d.remoteVersion || ''}`, rec.atMs);
      break;
    case 'trusted':
      lastRemoteVersion = d.remoteVersion || '';
      appendLog(t('trustedLog', { remote: d.remoteVersion, local: d.localVersion }), rec.atMs);
      break;
    case 'deployed':
      appendLog(t('deployedLog', { version: d.version }), rec.atMs);
      document.getElementById('status-line').textContent = t('statusDeployed', {
        version: d.version,
      });
      setBanner(t('statusDeployed', { version: d.version }), 'ok');
      break;
    case 'diagnosis':
      appendLog(d.output || '(empty)', rec.atMs);
      break;
    case 'error':
      appendLog(`${t('errorPrefix')}${d.message || ''}`, rec.atMs);
      setBanner(d.message || t('statusFailed'), 'error');
      break;
    case 'finished':
      if (!d.ok) {
        document.getElementById('status-line').textContent = t('statusFailed');
      } else if (d.action === 'inspect') {
        document.getElementById('status-line').textContent = t('statusInspectDone');
      } else if (d.action === 'diagnose') {
        document.getElementById('status-line').textContent = t('statusDiagnoseDone');
      }
      break;
    default:
      break;
  }
}

async function pollOnce(epoch) {
  if (pollInFlight) {
    pollPending = true;
    return;
  }
  pollInFlight = true;
  try {
    const res = await api(`/api/deployer/events?since=${lastSeq}`);
    if (epoch !== pollEpoch) return;
    running = Boolean(res.running);
    pendingInspection = res.pendingInspection || null;
    if (typeof res.oldestSeq === 'number' && res.oldestSeq > lastSeq + 1) {
      const skipped = res.oldestSeq - lastSeq - 1;
      appendLog(t('skippedEvents', { count: skipped }));
    }
    const events = Array.isArray(res.events) ? res.events : [];
    for (const rec of events) {
      if (rec.seq > lastSeq) {
        lastSeq = rec.seq;
        handleEvent(rec);
      }
    }
    renderButtonsAndFingerprint();
  } catch (err) {
    if (epoch === pollEpoch) setBanner(err.message, 'error');
  } finally {
    pollInFlight = false;
    if (pollPending) {
      pollPending = false;
      void pollOnce(pollEpoch);
    } else if (running && epoch === pollEpoch) {
      schedulePoll(pollEpoch);
    }
  }
}

function schedulePoll(epoch) {
  if (pollTimer) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
  pollTimer = setTimeout(() => {
    pollTimer = null;
    if (epoch !== pollEpoch) return;
    void pollOnce(epoch);
  }, 250);
}

function startPolling() {
  pollEpoch += 1;
  if (pollTimer) {
    clearTimeout(pollTimer);
    pollTimer = null;
  }
  if (pollInFlight) {
    pollPending = true;
    return;
  }
  void pollOnce(pollEpoch);
}

async function init() {
  const st = await api('/api/deployer/state');
  localVersion = st.version || '';
  lang = st.language === 'en' ? 'en' : 'ru';
  lastSeq = st.nextSeq || 0;
  running = Boolean(st.running);
  pendingInspection = st.pendingInspection || null;

  document.getElementById('app-version').textContent = `v${localVersion}`;
  document.getElementById('language-select').value = st.languagePreference || 'auto';

  const cfg = st.config || {};
  document.getElementById('fld-host').value = cfg.Host || '';
  document.getElementById('fld-port').value = String(cfg.Port || 22);
  document.getElementById('fld-user').value = cfg.Username || 'root';
  document.getElementById('fld-root').value = cfg.RemoteRoot || '/opt/eaw-localisation-hub';
  document.getElementById('fld-key').value = cfg.PrivateKeyPath || '';
  trustedFingerprint = cfg.HostFingerprint || '';
  trustedHost = cfg.Host || '';
  trustedPort = Number(cfg.Port || 22);

  applyI18n();
  document.getElementById('status-line').textContent = t('statusReady');
  if (running) startPolling();
}

document.getElementById('language-select').addEventListener('change', async (e) => {
  try {
    const res = await api('/api/deployer/language', {
      method: 'POST',
      body: { preference: e.target.value },
    });
    lang = res.language === 'en' ? 'en' : 'ru';
    applyI18n();
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('fld-host').addEventListener('input', renderButtonsAndFingerprint);
document.getElementById('fld-port').addEventListener('input', renderButtonsAndFingerprint);

document.getElementById('btn-pick-key').addEventListener('click', async () => {
  try {
    const res = await api('/api/deployer/pick-key', {
      method: 'POST',
      body: { initial: document.getElementById('fld-key').value.trim() },
    });
    if (res.path) document.getElementById('fld-key').value = res.path;
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('btn-inspect').addEventListener('click', async () => {
  document.getElementById('deploy-confirm').classList.add('hidden');
  setBanner('', 'ok');
  try {
    await api('/api/deployer/inspect', { method: 'POST', body: collectPayload() });
    running = true;
    renderButtonsAndFingerprint();
    startPolling();
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('btn-trust-accept').addEventListener('click', async () => {
  if (!pendingInspection) return;
  try {
    const res = await api('/api/deployer/trust-fingerprint', {
      method: 'POST',
      body: { fingerprint: pendingInspection.fingerprint, accept: true },
    });
    const cfg = res.config || {};
    trustedFingerprint = cfg.HostFingerprint || '';
    trustedHost = cfg.Host || '';
    trustedPort = Number(cfg.Port || 22);
    pendingInspection = null;
    startPolling();
    renderButtonsAndFingerprint();
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('btn-trust-reject').addEventListener('click', async () => {
  if (!pendingInspection) return;
  try {
    await api('/api/deployer/trust-fingerprint', {
      method: 'POST',
      body: { fingerprint: pendingInspection.fingerprint, accept: false },
    });
    pendingInspection = null;
    renderButtonsAndFingerprint();
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('btn-deploy').addEventListener('click', () => {
  document.getElementById('deploy-confirm').classList.remove('hidden');
});

document.getElementById('btn-deploy-cancel').addEventListener('click', () => {
  document.getElementById('deploy-confirm').classList.add('hidden');
});

document.getElementById('btn-deploy-confirm').addEventListener('click', async () => {
  document.getElementById('deploy-confirm').classList.add('hidden');
  setBanner('', 'ok');
  try {
    await api('/api/deployer/deploy', { method: 'POST', body: collectPayload() });
    running = true;
    renderButtonsAndFingerprint();
    startPolling();
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('btn-diagnose').addEventListener('click', async () => {
  document.getElementById('deploy-confirm').classList.add('hidden');
  setBanner('', 'ok');
  try {
    await api('/api/deployer/diagnose', { method: 'POST', body: collectPayload() });
    running = true;
    renderButtonsAndFingerprint();
    startPolling();
  } catch (err) {
    setBanner(err.message, 'error');
  }
});

document.getElementById('btn-clear-log').addEventListener('click', () => {
  document.getElementById('log-box').textContent = '';
});

init().catch((err) => setBanner(err.message, 'error'));
