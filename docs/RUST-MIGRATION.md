# План переноса EaW Localisation Hub на Rust (ветка `rust`)

Живой документ-трекер миграции. Предназначен для быстрого входа в контекст в любой новой сессии без чтения истории чата.

## Стратегия и приоритеты

1. **Приоритет №1 — клиент (убрать `node.exe` ~80 МБ и `node_modules` из поставки).**
   Сервер синхронизации и протокол **EHSP 21** (`docs/PROTOCOL.md`) на клиентских этапах не меняются; новый Rust-агент обязан быть полностью совместим с текущим Node.js-сервером и фронтендом Review (`apps/review`).
2. **Приоритет №2 — убрать PowerShell/WinForms-оболочку клиента** (лаунчеры, трей, окно настроек, админка, апдейтер, `deployer`) в пользу нативного Rust + WebView2.
3. **Приоритет №3 (позже) — сервер синхронизации (`apps/server`)** на `axum` + `tokio` + `yrs` + `eaw-core` для радикального снижения RAM (сейчас лимит Docker 384 МБ) и удаления Node.js из контейнера.
4. **Что НЕ переписываем на Rust:**
   - UI редактора `apps/review` (Monaco + TypeScript + CSS) — остаётся на TS/HTML/CSS внутри WebView2.
   - Мутирующие/сетевые Git-операции (`fetch`, `checkout`, `sparse-checkout`, `log`, `show`) — остаются через системный `git.exe` (`CREATE_NO_WINDOW`) ради 100% совместимости с GitHub Desktop, `.gitattributes` и credential helpers.

---

## Текущий статус по этапам

### Завершено

- [x] **Этап 1A — Cargo workspace, нативный CLI `eaw-hub.exe` и PoC `yrs` ↔ `yjs`**
  - Workspace `rust/Cargo.toml` (edition 2024, `unsafe_code = "forbid"` по умолчанию, `+crt-static` в `rust/.cargo/config.toml`).
  - `rust/apps/eaw-cli` → `eaw-hub.exe`: 1-в-1 замена `apps/agent/src/cli.mjs` (14 команд, loopback-only, `.no_proxy()`, без редиректов, constant-time HMAC `X-EaW-CLI-Owner`, потоковый лимит ответа `48 MiB`, сквозные тесты `test/eaw-hub-native.test.mjs`).
  - `rust/crates/yrs-compat`: подтверждена 1-в-1 совместимость `yrs 0.28.2` ↔ `yjs 13.6.27` при `OffsetKind::Utf16` (v1-апдейты с кириллицей и emoji, `RelativePosition`/`StickyIndex` с `assoc = 0/-1` + проверка `BranchPtr`, `UndoManager` с `tracked_origins` и 500 мс).
- [x] **Этап 1B — Нативный `EaWReview.exe`, крейт `eaw-win` и удаление Zig/C++**
  - `rust/apps/eaw-review` → `EaWReview.exe`: замена `apps/review-host/src/main.cpp`, статическая линковка `WebView2LoaderStatic` и CRT, Per-Monitor DPI V2, тёмная подложка до загрузки, размер окна по work area монитора, все ограничения WebView2 и синглтон английского оригинала.
  - `rust/crates/eaw-win`: пути `%LOCALAPPDATA%\EaWLocalisationHub`, чтение `ui-language.json`, Windows Credential Manager (`CredReadW`/`CredWriteW`/`CredDeleteW` с `Zeroizing` и очисткой `CredentialBlob`), проверка PID слушателя через `GetExtendedTcpTable`.
  - Удалены `apps/review-host/` и `scripts/bootstrap-zig.ps1`; CI (`.github/workflows/ci.yml`) и сборка пакетов переведены на Cargo (`--locked`).
- [x] **Этап 2A — Доменное ядро `rust/crates/eaw-core` (`9cc4604`, `fb52d99`)**
  - Чистый safe Rust (`unsafe_code = "forbid"`, без `regex`, `flate2` на `rust_backend` `miniz_oxide`, `serde_json/float_roundtrip`).
  - Перенесены и сверены дифференциальными тестами против `packages/shared/src/*.mts`: `constants`, `permissions`, `text`, `localisation/{keys,records,markup,language,replace}`, `ai_localisation`, `merge/{mod,state,wire}`, `protocol`, `ui_language` (встроенный `en.json`).
  - Закрыты находки код-ревью: паника перевёрнутых якорей в `merge`, `MultiGzDecoder` + ограничение суммарного размера, линейная сложность в `markup`/`ai_localisation`/`ui_language`/`merge`, `occ:N:` при пробелах перед `:`, path traversal в `is_tracked_relative_path`.

- [x] **Этап 2B — Перенос Desktop Agent (`apps/agent` → `rust/apps/eaw-agent`) и удаление `node.exe`**
  - [x] **2B-1:** каркас `rust/apps/eaw-agent` (`unsafe_code = "forbid"`), Named Pipe instance lock (`CreateNamedPipeW`) и файловая идентичность (`GetFileInformationByHandle` + `GetFinalPathNameByHandleW`) в `eaw-win`, `tracked_fs` (handle-verified чтение/запись + `.gitattributes`/EOL + атомарная замена без удаления цели при ошибке), `config`, `instance_registry`, обёртка `git` (поиск Git / GitHub Desktop, `history`, `context`, `recovery`), `diff_cache` (gzip JSON + LRU pruning), параллельный индекс ключей (`rayon` + `scripted_localisation` + HOI4 getters), `localisation::analysis`, `localisation::audit`, `localisation::replace_workflow`.
  - [x] **2B-2:** локальный loopback HTTP/WS сервер (`axum` + `tokio`, `review_server.rs`) со строгим CSP (`frame-src 'self'`), статика `review-web`, `review_host` (`review-endpoint`, `<port>.session` UTF-16LE HMAC, запуск `EaWReview.exe` с очищенными `WEBVIEW2_*`), `cli_api` (полная совместимость с `eaw-hub.exe`), `session` (`watchSession`, `agent-http`, прямое чтение токена через `eaw-win::credentials`, `ui-language`), `repo_sync` (неинтерактивный `fetch` + безопасный `--ff-only`), `codex/` (`CodexRpc` JSON-RPC + `DeepSeek`/`Kimi` с `Zeroizing` + LRU кэш автопроверки).
  - [x] **2B-3:** живой `AgentHub` (`agent_hub.rs`), единый координатор владения checkout (`CheckoutGate` в `checkout_gate.rs`), preflight-декодер `yrs` v1 (`crdt.rs`, лимиты структур/элементов/глубины `Any` + только root `"content"`, `OffsetKind::Utf16`), полная сессия документа (`document.rs`, `document_actions.rs`, `document_disk.rs`, `document_recovery.rs`: CRDT `reviewUpdate`, легаси `edit`/`snapshot`, `undo`/`redo`, `activate`/`cursor`, личные проекции, восстановление неподтверждённых апдейтов, `notify` file watcher и слияние внешних правок, стабилизация смены Git-ветки), нативные `cli_commands.rs` и `ticket_workflow.rs`, сквозная проверка с реальным Node-сервером (EHSP 21), реальным `apps/review` в WebView2 (`EaWReview.exe`) и `eaw-hub.exe` (`test/eaw-agent-native.test.mjs`).
  - [x] **2B-4:** нативный зашифрованный бэкап (`eaw_core::backup_crypto`, `eaw-agent backup`, формат `EAWHUBENC1\0` с `scrypt` + `AES-256-GCM`, совместимый с `packages/shared/src/backup-crypto.mts`), режимы `--check-codex` и `--client-metadata`, переключение `scripts/build-client-package.ps1`, `installer/EaWLocalisationHub.iss` (с `[InstallDelete]` для очистки `node.exe`/`node_modules` при обновлении), лаунчеров (`start-agent-ui.ps1`, `start-agent.ps1`, `install-client.ps1`, `install-codex.ps1`, `backup-server.ps1`, `update-client.ps1`, `agent-status.ps1`, `ui-language.ps1`) и CI (`.github/workflows/ci.yml`) на нативный `eaw-agent.exe`. **Удалены `node.exe` и `node_modules` из клиентской поставки:** клиентский ZIP уменьшился с **37.60 MiB (39.4 МБ)** до **6.38 MiB (6.69 МБ)** (`19.05 MiB` в распакованном виде, 0 артефактов Node.js).

- [x] **Этап 3 — Убрать PowerShell/WinForms-оболочку клиента и Deployer**
  - [x] **3A — Нативный Deployer (`rust/apps/eaw-deployer` → `eaw-deployer.exe`):** перенесён `apps/deployer` на `russh` (`ring`) + `russh-sftp` + чистый Rust `tar`/`flate2` (`#![forbid(unsafe_code)]`, постоянное сравнение SHA-256 отпечатка хоста, `Zeroizing` для паролей/ключей, без зависимости от системного `tar.exe` и `ssh2`). Переключены `scripts/build-deployer-package.ps1`, `scripts/verify-deployer-package.ps1`, `scripts/deploy-server-ui.ps1`, `ci.yml` и `test/publication.test.mjs`. **Удалён последний `node.exe` и `node_modules\ssh2` из всех Windows-поставок:** архив Deployer уменьшился с **36.09 MiB** до **2.39 MiB** (`6.13 MiB` в распакованном виде, 0 артефактов Node.js).
  - [x] **3B:** нативный лаунчер, трей и апдейтер.
    - [x] Запуск Review через `eaw-agent review [FILE]` из ярлыка и окна Agent. Восстановление последнего документа и тикета, выбор файла через Win32.
    - [x] 3B-1. `eaw-agent update --project-root DIR --check|--install [--operation-id UUID] [--json]` и `--cancel UUID`. Установка запускает временную копию агента вне каталога поставки с `Stdio::null()`, двусторонним handshake (`ready`/`go`), непрерывным именованным событием отмены (`Local\EaWHubClientUpdateCancel-<uuid>`), `CancelLock`, `Local\EaWHubAgentStartGate` + `Local\EaWHubClientUpdateStopping`, статусом `restart-required` (код `3010`), изолированной публикацией ошибок занятого мьютекса (`update-op-<uuid>.json`) и переоткрытием нативной панели `eaw-agent.exe panel --after-update`.
    - [x] 3B-2. `install-codex` вызывается установщиком от исходного пользователя. `backup-run` читает Credential Manager, проверяет записанные байты перед ротацией, изолирует ротацию по хешу нормализованного origin сервера, отклоняет дубли путей и сохраняет пустые манифесты под префиксом `eaw-hub-empty-<hash>-` без вытеснения содержательных копий. `backup-schedule` регистрирует ежедневный запуск через COM Task Scheduler (InteractiveToken, LeastPrivilege).
    - [x] 3B-3. `eaw-agent tray` запускает отдельный экземпляр того же бинарника с меню RU/EN, открывает/закрывает нативную WebView2-панель (`eaw-agent panel --native-tray`). `tray --autostart on|off` управляет HKCU Run (`eaw-agent.exe tray --start`) и удаляет старый Startup `.lnk`.
  - [x] **3C:** WebView2-панель управления вместо WinForms (`start-agent-ui.ps1`, `repository-sync-ui.ps1`, `cli-access-ui.ps1`, `server-admin-ui.ps1`, `admin-audit-ui.ps1`, `deploy-server-ui.ps1`).
    - [x] **3C-1:** нативная WebView2-панель `eaw-agent panel [--after-update] [--native-tray] [--tab ...]` на базе `EaWReview.exe` (`panel=control`, `1040×760`, UTF-16LE HMAC + PID-проверка, строгий CSP, `eaw_win::pick_folder`): вкладки **Agent и настройки**, **Аккаунт**, **Git-синхронизация**, **Доступ CLI**, **Обновления**.
    - [x] **3C-2:** вкладки **Команда / Админ** (сессия управления с 100-секундным окном свежести, `credential_lock` + `auth_epoch`, отзыв при выходе/закрытии, пользователи, роли, восстановление, временный пароль, приглашения), **Журнал аудита** и **Бэкапы** в `eaw-agent panel --tab admin|audit|backups`.
    - [x] **3C-3:** WebView2-интерфейс Deployer `eaw-deployer ui` на базе `EaWReview.exe` (`panel=deployer`, `760×720`, `eaw_win::pick_file`, подтверждение SSH-отпечатка → `deployer.json`, дренаж активного деплоя при закрытии окна, диагностика VPS).
  - [x] **3D:** финальное переключение ярлыков, установщика Inno Setup, `tray.rs` / `review_launcher.rs` и сборок Client/Deployer пакетов на чистые нативные `.exe` (**0 PowerShell-скриптов и 0 артефактов Node.js** в поставляемых клиентских и deployer ZIP-архивах и установщике; сохранён переходный 1-строчный `packages\shared\src\constants.mts` на один релиз для обновления с `0.8.9-beta.6`).
- [x] **Этап 3E — Стабилизация нативного клиента перед переносом сервера (по итогам сквозного ревью `6cbd626` и контрольного ревью `f7f6e66`)**
  - [x] **3E-1 — Поставка, трей, Control Panel и Deployer:** версия `0.8.9-beta.7` (совместима с автоапдейтером `0.8.9-beta.6`), поиск корня установки в `tray.rs` по `client-metadata.json`/`review/EaWReview.exe`, минимальный WebView2 Runtime `122.0.2365.46` (`ICoreWebView2_22`), нормализация `http(s)://` → `ws(s)://` в Control Panel, обновление формы Git Sync при смене репозитория, запуск `eaw-agent tray` при закрытии панели с `KeepInTray`, разделение `--check` и `update-status.json`, удалённая блокировка + UUID в `eaw-deployer`, строгая проверка `/health` (`ok` + версия + EHSP + таймаут) и очистка `/tmp` при ошибке SFTP.
  - [x] **3E-2 — Ядро `eaw-agent`, `CheckoutGate`, CRDT, миграция и `merge`:** перезагрузка токена на лету (`reloadReviewCredential` + синхронный отзыв CLI-грантов и закрытие Review WS + перезапуск `session_task`), миграция старых `.update` из `pending-document-updates` (с сохранением исходника до `sync-flushed` и учётом в `repo_sync`), вынос `git fetch` из `CheckoutGate` + буфер 1024 + защита от тихой потери CRDT (`force_resync`), разделение лимитов 12 МиБ (входящий) и 8 МиБ (исходящий `MAX_CRDT_UPDATE_BYTES`) + карантин `.oversized-*.bak`, повторная проверка `external` под `CheckoutGate` в `receive_disk_merge`, строгий UTF-8 и `(branch, head)` в пакетной замене, `(workspace, head)` и апостроф (`is_valid_record_key`) в CLI, линейное восстановление ключей с внутренними комментариями в `eaw-core/src/merge/mod.rs`.
  - [x] **3E-3 — Полный паритет Review и комнат документов:** чистый `file-outdated` не блокирует Git Sync и закрытая комната сбрасывает `dirty`, новые тикеты (`canSeed=true`) инициализируются из `baseCommit`/снимка без сравнения с рабочим деревом и запрашивают `/snapshot?file=`, `synced.directory` / `directory` публикуют `reservationTargetSnapshot`, читатель (`mod-contributor`) с грязным диском получает `documentReady` и его no-op `replay()` не вызывает ошибку, вторая вкладка получает полный `publish_client_view()`, относительные якоря комментариев/правок/броней пересчитываются после правок, буферы Review WS/multiplex увеличены до `4096` с батч-отправкой с бэкпрешером, `publish_variants()` обновляется после `materialise()`, а `personalFileStatus` содержит обязательное поле `message`.
  - [x] **3E-4 — Контрольная доводка после ревью `6cbd626..f7f6e66`:** фиксация ревизии сессии до ожидания `CheckoutGate` и привязка `AgentHub::request_for_revision`, периодическая сверка Credential Manager раз в 60 с + предупреждение `agentSyncWarning`, коммутативное слияние всех native+legacy `.update` (включая URL с `/`) с удалением только подтверждённых файлов, предпроверка 8/12 МиБ до мутации `self.doc` + no-op `reviewUpdate` replay до 12 МиБ + немедленный выход при карантине, ретрай `/api/tickets/{id}/snapshot` и строгий read-only режим для archived/applied/closed тикетов, привязка предпросмотра пакетной замены к `(branch, head)`, выделенная 5-секундная задача `checkout_task`, проверка `pinned_head` под `CheckoutGate` в CLI, `tray --ensure-running` с `AGENT_START_GATE_MUTEX`/`UPDATE_STOPPING_EVENT`, защита `btn-git-save` от смены репозитория, `O(1)` UTF-16 индекс якорей, линейная обработка смешанных групп и сохранение локального порядка в `merge/mod.rs`, канонизация `remote_root` + выделенный `/tmp/eaw-hub-deploy-uploads` + строгий POSIX `awk` top-level `/health` JSON-парсер и `wget --tries=1` в `eaw-deployer`.
  - [x] **3E-5 — Финальная стабилизация после ревью `f7f6e66..3567db1`:** исправлена проверка `archivedAt: ""` для обычных `draft`-тикетов (+ сквозной тест с живым Node-сервером в `test/eaw-agent-native.test.mjs`), `auth_request_for_revision` на всех изменяющих HTTP-ручках `review_server.rs`, откат мутации `self.doc` при `PersistError::Io`, `skip_gc` scratch-проверка CRDT (учёт `UndoManager`) и учёт серверного бюджета `stateBudgetBytes + incoming`, единый `handle_disk_reverted_to_baseline` в `check_disk`/`receive_disk_merge`, независимый `git_blocked` для `git-status: conflict`, миграция legacy JS `merge-bases` без `head`, нормализованный URL + сверка SHA-256 перед удалением recovery + изоляция тикетного recovery (`ticket-` префикс и `.readonly-ticket-*.bak`), локальный WS лимит 16 МиБ Base64 для полных 12 МиБ replay, поддержка `sameAs`/`baseSource`/`patch` для персональных проекций, принудительный разрыв WS (`1011`) при таймауте батча, `credentialError` в `/api/review-access` и панели, удержание `AGENT_START_GATE_MUTEX` до создания HWND трея, `MaterialiseOutcome`, двухпроходный `O(n)` `restore_bulk_key_placeholders` и восстановление пустых разделителей в `merge/mod.rs`, разрешение симлинков `cd -P` и строгая проверка закрывающей `}`/дублей + дедлайна в `eaw-deployer`.
  - [x] **3E-6 — Точечное закрытие дефектов `3567db1..dd98994`:** отбор непересекающихся планов с последовательным fallback при переставленных якорях + `O(n)` поиск лишней пустой строки и `HashMap`-индексы в `eaw-core/src/merge/mod.rs` (+ дифференциальный тест против `merge.mts`), сохранение незавершённого `pending_seed_text` при `PersistError::Io` и запрет `documentReady` на пустом документе, блокировка рассинхронизированной вкладки (`crdt-desynced`) и отказ от апдейтов с `pending_update`/`pending_ds`, откат превысившего лимит `undo`/`redo` через пересоздание `Doc` (`doc_corrupted`) вместо обратного `redo`, закрепление `request_session_rev` для `POST /api/cli/v1/grants`, пересборка `Doc` из подтверждённого серверного снимка при карантине закрытого тикета, различение `Close(1008)` по rate-limit и по лимиту размера, пересчёт GC-бюджета `server_state_bytes` после `sync-flushed`, обязательная scratch-проверка при удалениях и в `receive_disk_merge`, `ClearOutcome::ChangedOnDisk` и проверка SHA-256 при карантине + авто-миграция `ws-` префикса, лимит 16 МиБ на `open.textBase64`, выход Review WS при `out_tx.closed()`, сброс `batchDepth` при переподключении Review, диагностика неответного `live_session` в панели и ранний `trap 'rm -f -- "$UPLOAD"' EXIT` в `eaw-deployer`.
  - [x] **3E-7 — Завершение хвостовых замечаний `dd98994..4d9905e`:** исключение `desynced`-вкладок из `publish_document`/`publish_update`/`can_write_now`, сохранение `pending_seeds` в `AgentHub` и защита от `seed_ambiguous` на пустом `server_image` при `canSeed=false`, сверка SHA-256 перед записью recovery (`save_checked` + `PersistError::MergedNeedResync`), фиксация подтверждённых `server_image`/`server_state_bytes` до слияния `ChangedOnDisk` и рассылка дельты локальным вкладкам, флаг `documentSync.reset` в `apps/review` для авторитетной переинициализации `Y.Doc`, безусловный сброс `shared_pending`/`pending_seed_text` у закрытого тикета, завершение миграции `ws-` до публикации `state.identity`, лимит 22 МиБ на локальный `open.textBase64`/WS-фрейм (под полные 16 МиБ файлы), разбиение на непересекающиеся планы + пересекающиеся компоненты в `merge/mod.rs`, реальный HTTP-тест задержанного тела `POST /api/cli/v1/grants`.

### В работе

- *(подготовка к Этапу 4)*

### Запланировано далее

- [ ] **Этап 4 — Сервер синхронизации (`apps/server` → `rust/apps/eaw-server`)**
  - `axum` + `tokio-tungstenite` + `yrs` (с ограниченным декодером) + `eaw-core` + `scrypt` + минимальный Docker-образ без Node.js.
  - Совместимость формата `/data` (`auth.json`, `documents/*.yjs` + metadata JSON, `audit/`, `tickets/`).

---

## Обязательные инварианты (не нарушать на всех этапах)

1. **`yrs` всегда с `OffsetKind::Utf16`:** по умолчанию `yrs` считает в UTF-8, а Yjs/Monaco работают в UTF-16.
2. **Безопасное декодирование CRDT v1:** в `yrs 0.28.2` декодер `Any` рекурсивен — входящие сетевые апдейты в `eaw-agent` (Этап 2B-3) и `eaw-server` (Этап 4) нельзя отдавать напрямую в `Update::decode_v1` без предварительного сканера с лимитом глубины/элементов или изоляции, плюс проверять, что добавляется только root `"content"`.
3. **Безопасный tracked-file I/O:** строкового фильтра `is_tracked_relative_path` недостаточно — любое чтение/запись локализации обязано открывать файл, проверять каноническую принадлежность корню репозитория и совпадение файловой идентичности (`BY_HANDLE_FILE_INFORMATION`: volume serial + file index) до чтения и перед атомарной заменой.
4. **Авторизация ≠ проверка роли:** `eaw_core::permissions::document_control_allowed(None, ...)` разрешает операции, когда роли не переданы — `eaw-agent` обязан отдельно требовать подтверждённую `synced.identity` до вызова ролевых предикатов.
5. **Изоляция Review и локального API:** все HTML-ответы Review обязаны отдавать строгий CSP (`frame-src 'self'`), `127.0.0.1` loopback-only, проверка `Origin` и capability-token, очищенное окружение при запуске `EaWReview.exe` (чтобы `WEBVIEW2_USER_DATA_FOLDER` и аналогичные переменные не переопределяли профиль).
6. **Дисциплина `unsafe`:** чистые крейты (`eaw-cli`, `eaw-core`, `eaw-agent`, `yrs-compat`) остаются под `unsafe_code = "forbid"`; Win32/COM FFI изолируется в `eaw-win` / `eaw-review` узкими обёртками с комментариями `// SAFETY:`.

---

## Команды проверки

```powershell
# Rust workspace
Push-Location rust
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
Pop-Location

# Node / упаковка / публикации
npm run typecheck
npm run check:publication
npm run check:format
node --test test/eaw-hub-native.test.mjs test/architecture.test.mjs test/publication.test.mjs
```
