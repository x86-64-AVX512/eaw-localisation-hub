import crypto from 'node:crypto';
import fs from 'node:fs';
import fsPromises from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import process from 'node:process';
import { fileURLToPath } from 'node:url';
import { WebSocket, WebSocketServer } from 'ws';
import { createCliApi } from './cli-api.mjs';
import { CLI_ROUTE } from './cli-protocol.mjs';
import { MAX_MESSAGE_BYTES, MAX_KEY_REPLACEMENT_REQUEST_BYTES } from '../../../packages/shared/src/constants.mts';
import {
  normaliseTrackedPath,
  readTrackedTextFile,
  withoutUtf8Bom,
  withUtf8Bom,
  writeTrackedTextFile,
} from '../../../packages/shared/src/text.mts';
import { validateClientMessage } from '../../../packages/shared/src/protocol-schema.mts';
import { handleTicketReviewApi } from './ticket-review-api.mjs';
import { listenReviewEndpoint, loadReviewEndpoint, respondToReviewOwnerProbe } from './review-endpoint.mts';
import { fileHistoryDiff, listFileHistory } from './git-file-history.mts';
import { runGitSync } from './git-executable.mts';
import { prepareLocalisationAudit } from './localisation-audit.mjs';
import { getLocalisationKeyIndex } from './localisation-key-index.mjs';
import { inspectLocalisationFile } from './localisation-file-analysis.mjs';
import { currentGitFileBlobAsync } from './git-ticket-context.mts';
import { confirmDiskMaterialisation } from './disk-reconciliation.mjs';
import { DiffCache } from './diff-cache.mjs';
import { handleRepositorySyncApi } from './repository-sync-api.mjs';
import { canEditDocument } from '../../../packages/shared/src/document-permissions.mts';
import { handleUiLanguageApi } from './ui-language.mjs';
import { attachReviewMultiplexer } from './review-multiplexer.mjs';
import { CodexLocalisationAssistant } from './codex-localisation.mjs';
import { handleAiReviewApi } from './ai-review-api.mjs';
import { REVIEW_SESSION_CLOSED } from './agent-session.mjs';
import { createReviewHostLauncher, publishReviewHostEndpoint } from './review-host-launch.mjs';

const STATIC_FILES = new Map([
  ['/', ['index.html', 'text/html; charset=utf-8']],
  ['/index.html', ['index.html', 'text/html; charset=utf-8']],
  ['/app.js', ['app.js', 'text/javascript; charset=utf-8']],
  ['/app.css', ['app.css', 'text/css; charset=utf-8']],
  ['/editor.worker.js', ['editor.worker.js', 'text/javascript; charset=utf-8']],
  ['/spellcheck-worker.js', ['spellcheck-worker.js', 'text/javascript; charset=utf-8']],
  ['/syntax-worker.js', ['syntax-worker.js', 'text/javascript; charset=utf-8']],
]);

function tokenMatches(actual, expected) {
  const actualBytes = Buffer.from(String(actual ?? ''), 'utf8');
  const expectedBytes = Buffer.from(expected, 'utf8');
  return actualBytes.length === expectedBytes.length && crypto.timingSafeEqual(actualBytes, expectedBytes);
}

function bearerToken(request) {
  const header = String(request.headers.authorization ?? '');
  return header.startsWith('Bearer ') ? header.slice(7) : '';
}

function normaliseEnglishPath(repository, absolutePath) {
  const root = path.resolve(repository);
  const file = path.resolve(absolutePath);
  const relative = path.relative(root, file).replaceAll('\\', '/');
  if (
    !/^localisation\/(?:english|replace\/english)\/.+\.ya?ml$/iu.test(relative) ||
    relative.startsWith('../') ||
    path.isAbsolute(relative)
  ) {
    throw new Error('English file is outside the supported English localisation folders');
  }
  const canonicalRoot = fs.realpathSync.native(root);
  const canonicalFile = fs.realpathSync.native(file);
  const canonicalRelative = path.relative(canonicalRoot, canonicalFile).replaceAll('\\', '/');
  if (!canonicalRelative || canonicalRelative.startsWith('../') || path.isAbsolute(canonicalRelative)) {
    throw new Error('English file resolves outside the repository');
  }
  return relative;
}

async function listLocalisationFiles(repository) {
  const result = [];
  async function visit(directory) {
    let entries = [];
    try {
      entries = await fsPromises.readdir(directory, { withFileTypes: true });
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      return;
    }
    for (const entry of entries) {
      const absolute = path.join(directory, entry.name);
      if (entry.isDirectory()) await visit(absolute);
      else if (entry.isFile() && /\.ya?ml$/iu.test(entry.name)) {
        try {
          const relativePath = normaliseTrackedPath(repository, absolute);
          result.push({ path: absolute, relativePath });
        } catch {
          /* A file outside the canonical repository is omitted. */
        }
      }
      if (result.length >= 10_000) return;
    }
  }
  await visit(path.join(repository, 'localisation'));
  return result.sort((left, right) => left.relativePath.localeCompare(right.relativePath, 'ru'));
}

async function writeLastReview(options, value) {
  const target = path.join(options.state, 'last-review.json');
  const temporary = `${target}.${process.pid}.${crypto.randomUUID()}.tmp`;
  await fsPromises.mkdir(path.dirname(target), { recursive: true });
  try {
    await fsPromises.writeFile(temporary, `${JSON.stringify(value)}\n`, { encoding: 'utf8', mode: 0o600 });
    await fsPromises.rename(temporary, target);
    await fsPromises.chmod(target, 0o600).catch(() => {});
  } finally {
    await fsPromises.rm(temporary, { force: true }).catch(() => {});
  }
}

async function readJsonBody(request, maximumBytes = 64 * 1024, tooLargeMessage = 'Request body is too large') {
  const chunks = [];
  let size = 0;
  for await (const chunk of request) {
    size += chunk.length;
    if (size > maximumBytes) throw new Error(tooLargeMessage);
    chunks.push(chunk);
  }
  return chunks.length ? JSON.parse(Buffer.concat(chunks).toString('utf8')) : {};
}

function secureHeaders(response, contentType) {
  const loopbackSocket = response.socket?.localPort ? ` ws://127.0.0.1:${response.socket.localPort}` : '';
  response.setHeader('Content-Type', contentType);
  response.setHeader('Cache-Control', 'no-store');
  response.setHeader('X-Content-Type-Options', 'nosniff');
  response.setHeader('Referrer-Policy', 'no-referrer');
  response.setHeader('Cross-Origin-Opener-Policy', 'same-origin');
  response.setHeader('Cross-Origin-Resource-Policy', 'same-origin');
  response.setHeader(
    'Content-Security-Policy',
    [
      "default-src 'self'",
      "script-src 'self'",
      "style-src 'self' 'unsafe-inline'",
      "img-src 'self' data:",
      "font-src 'self' data:",
      "worker-src 'self' blob:",
      `connect-src 'self'${loopbackSocket}`,
      "object-src 'none'",
      "base-uri 'none'",
      "form-action 'self'",
      "frame-src 'self'",
      "frame-ancestors 'self'",
    ].join('; '),
  );
}

export function queueMaterialisation(binding, operation) {
  const previous = Promise.resolve(binding.materialisationWrite).catch(() => {});
  const current = previous.then(async () => {
    binding.materialisationActive = true;
    binding.materialisationEpoch = (binding.materialisationEpoch ?? 0) + 1;
    try {
      return await operation();
    } finally {
      binding.materialisationActive = false;
      binding.materialisationEpoch += 1;
    }
  });
  binding.materialisationWrite = current;
  return current;
}

class ReviewClient {
  constructor(socket, hub) {
    this.websocket = socket;
    this.hub = hub;
    this.clientId = `review-${process.pid}-${crypto.randomUUID()}`;
    this.kind = 'review';
    this.documents = new Map();
    this.activeDocumentPath = null;
    this.authenticated = true;
    this.closed = false;
    this.materialisationTimers = new Map();
    this.socket = { destroy: () => socket.terminate() };
    socket.on('message', (data, binary) => this.receive(data, binary));
    socket.on('close', () => this.close());
    socket.on('error', () => this.close());
  }

  receive(data, binary) {
    if (binary || data.length > MAX_MESSAGE_BYTES) {
      this.websocket.close(1009, 'Message too large');
      return;
    }
    try {
      const message = validateClientMessage(JSON.parse(data.toString('utf8')));
      if (message.type === 'open') {
        this.reviewCrdt = message.crdt === 'yjs-v1';
        this.compactVariants = message.variants === 'compact-v1';
      }
      this.hub.receiveClientMessage(this, message);
      if (message.type === 'activate' && typeof message.path === 'string') {
        const state = this.documents.get(path.resolve(message.path));
        if (state)
          void writeLastReview(this.hub.options, {
            schema: 1,
            path: path.resolve(message.path),
            relativePath: state.binding.relativePath,
            ticket: state.binding.ticketId ?? '',
            updatedAt: new Date().toISOString(),
          }).catch(() => {});
      }
      if (
        typeof message.path === 'string' &&
        typeof message.type === 'string' &&
        [
          'edit',
          'snapshot',
          'reviewUpdate',
          'undo',
          'redo',
          'suggestionAccept',
          'suggestionRevert',
          'historyRestore',
          'externalConflictResolve',
        ].includes(message.type)
      ) {
        this.scheduleMaterialisation(message.path);
      }
    } catch {
      this.send({ type: 'error', message: 'Некорректная команда Review-клиента.' });
      this.websocket.close(1008, 'Invalid command');
    }
  }

  send(message) {
    if (this.websocket.readyState === WebSocket.OPEN) {
      this.websocket.send(JSON.stringify(message));
    }
    if (message.type === 'replace' || message.type === 'saveRequested') {
      this.scheduleMaterialisation(message.path);
    }
  }

  scheduleMaterialisation(absolutePath) {
    if (!absolutePath) return;
    clearTimeout(this.materialisationTimers.get(absolutePath));
    const timer = setTimeout(() => {
      this.materialisationTimers.delete(absolutePath);
      const state = this.documents.get(path.resolve(absolutePath));
      if (!state) return;
      // Several projection refreshes (or Review windows) can request the same
      // file at once. Serialise writes so an older save cannot finish last.
      const binding = state.binding;
      void queueMaterialisation(binding, () => this.materialiseNow(absolutePath, state)).catch(() =>
        this.send({ type: 'error', message: 'Не удалось безопасно сохранить локальный файл.' }),
      );
    }, 500);
    timer.unref();
    this.materialisationTimers.set(absolutePath, timer);
  }

  async materialiseNow(absolutePath, state) {
    if (
      this.closed ||
      this.documents.get(path.resolve(absolutePath)) !== state ||
      !state.initialised ||
      !state.initialReconciled ||
      state.binding.gitWritable === false ||
      state.pendingExternal ||
      state.binding.ticketId ||
      this.hub.workspaceBlocked ||
      this.hub.gitOperationInProgress?.()
    )
      return;
    const materialisationMode = state.binding.personalMaterialisationMode;
    const expectedGitBlob = state.binding.gitState?.localBlob;
    if (!canEditDocument(this.hub.identity, state.binding.relativePath)) return;
    const materialised =
      typeof state.binding.localFileText === 'function' ? state.binding.localFileText() : state.binding.text.toString();
    if (materialised === null || !state.binding.synced) return;
    state.materialisationExpected = materialised;
    state.materialisationDeadline = Date.now() + 5000;
    state.materialisationMismatch = null;
    let materialisationInvalidated = false;
    let materialisationSucceeded = false;
    try {
      await writeTrackedTextFile(this.hub.options.repo, absolutePath, withUtf8Bom(materialised), {
        expectedText: state.diskBase,
        isCurrent: async () => {
          const stillCurrent = () =>
            !this.closed &&
            this.documents.get(path.resolve(absolutePath)) === state &&
            state.initialReconciled &&
            state.binding.synced &&
            state.binding.gitWritable !== false &&
            canEditDocument(this.hub.identity, state.binding.relativePath) &&
            !this.hub.workspaceBlocked &&
            !state.pendingExternal &&
            !this.hub.gitOperationInProgress?.() &&
            state.binding.gitState?.localBlob === expectedGitBlob &&
            state.binding.personalMaterialisationMode === materialisationMode &&
            ((materialisationMode === 'git' && Boolean(expectedGitBlob)) ||
              (typeof state.binding.localFileText === 'function'
                ? state.binding.localFileText()
                : state.binding.text.toString()) === materialised);
          const gitMatches =
            stillCurrent() &&
            (!expectedGitBlob ||
              (await currentGitFileBlobAsync(this.hub.options.repo, state.binding.relativePath)) === expectedGitBlob);
          const current = gitMatches && stillCurrent();
          materialisationInvalidated = !current;
          return current;
        },
      });
      materialisationSucceeded = true;
    } catch (error) {
      if (error.code === 'EAW_EXTERNAL_CHANGE') {
        state.materialisationExpected = null;
        state.materialisationDeadline = 0;
        state.binding.scheduleDiskCheck(this, absolutePath, state, 0);
      } else this.send({ type: 'error', message: 'Не удалось безопасно сохранить локальный файл.' });
    }
    if (materialisationSucceeded && !materialisationInvalidated) {
      confirmDiskMaterialisation(state.binding, absolutePath, state, materialised);
    }
    // State can advance while the temporary file is being flushed. A later
    // projection may already be ready, so retry instead of losing the save.
    const latest =
      typeof state.binding.localFileText === 'function' ? state.binding.localFileText() : state.binding.text.toString();
    if (!this.closed && (materialisationInvalidated || (latest !== null && latest !== materialised))) {
      this.scheduleMaterialisation(absolutePath);
    }
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    for (const timer of this.materialisationTimers.values()) clearTimeout(timer);
    this.materialisationTimers.clear();
    this.hub.detachClient(this);
  }
}

async function writeDiscovery(options, value) {
  const discoveryPath = path.join(options.state, 'review-session.json');
  await fsPromises.mkdir(path.dirname(discoveryPath), { recursive: true });
  const temporary = `${discoveryPath}.${process.pid}.tmp`;
  await fsPromises.writeFile(temporary, `${JSON.stringify(value)}\n`, { encoding: 'utf8', mode: 0o600 });
  await fsPromises.chmod(temporary, 0o600).catch(() => {});
  await fsPromises.rename(temporary, discoveryPath);
  await fsPromises.chmod(discoveryPath, 0o600).catch(() => {});
  return discoveryPath;
}

function requestIsLoopback(request, port) {
  const host = String(request.headers.host ?? '').toLowerCase();
  return host === `127.0.0.1:${port}` && request.socket.remoteAddress === '127.0.0.1';
}

export async function startReviewServer(hub, options) {
  const endpoint = await loadReviewEndpoint(options);
  const reviewHost = createReviewHostLauncher();
  const cli = await createCliApi(hub, options.state);
  const diffCache = hub.diffCache ?? new DiffCache(path.join(options.state, 'diff-cache'));
  await diffCache.initialise();
  let spellingDictionaryPromise = null;
  const localisationAssistant = new CodexLocalisationAssistant({
    profileDirectory: path.resolve(options.state, 'review-codex'),
  });
  let keyIndexSnapshot = null;
  let keyIndexTag = '';
  const webRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'review-web');
  const server = http.createServer(async (request, response) => {
    const { token } = endpoint;
    const address = server.address();
    const port = typeof address === 'object' && address ? address.port : 0;
    if (!requestIsLoopback(request, port)) {
      response.writeHead(403).end();
      return;
    }
    let requestUrl;
    try {
      requestUrl = new URL(request.url ?? '/', `http://127.0.0.1:${port}`);
    } catch {
      response.writeHead(400).end();
      return;
    }
    if (respondToReviewOwnerProbe(request, response, requestUrl, token)) return;
    if (requestUrl.pathname.startsWith(CLI_ROUTE)) {
      const bearer = bearerToken(request);
      await cli.handle(request, response, requestUrl, {
        port,
        reviewAuthorised: () => tokenMatches(bearer, token),
        bearer,
        readJsonBody,
        secureHeaders,
      });
      return;
    }
    if (requestUrl.pathname === '/api/review-access' && ['GET', 'POST'].includes(request.method)) {
      if (
        (request.headers.origin && request.headers.origin !== `http://127.0.0.1:${port}`) ||
        !tokenMatches(bearerToken(request), token)
      ) {
        response.writeHead(403).end();
        return;
      }
      try {
        await hub.requireReviewAccess?.();
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify({ allowed: true }));
      } catch (error) {
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify({ allowed: false, error: error.message }));
      }
      return;
    }
    if (
      hub.reviewAccess === 'denied' &&
      requestUrl.pathname.startsWith('/api/') &&
      requestUrl.pathname !== '/api/ui-language'
    ) {
      response.writeHead(401).end();
      return;
    }
    if (requestUrl.pathname === '/api/review-open-result' && request.method === 'POST') {
      if (request.headers.origin !== `http://127.0.0.1:${port}` || !tokenMatches(bearerToken(request), token)) {
        response.writeHead(403).end();
        return;
      }
      const result = requestUrl.searchParams.get('result');
      const reported =
        (result === 'opened' || result === 'failed') &&
        reviewHost.report(requestUrl.searchParams.get('launch'), result === 'opened');
      response.writeHead(reported ? 204 : 404).end();
      return;
    }
    if (requestUrl.pathname.startsWith('/api/ai-localisation/')) {
      if (
        (request.headers.origin && request.headers.origin !== `http://127.0.0.1:${port}`) ||
        !tokenMatches(bearerToken(request), token)
      ) {
        response.writeHead(403).end();
        return;
      }
      await handleAiReviewApi(request, response, requestUrl, {
        assistant: localisationAssistant,
        readJsonBody,
        secureHeaders,
      });
      return;
    }
    if (requestUrl.pathname === '/api/ui-language') {
      if (request.headers.origin && request.headers.origin !== `http://127.0.0.1:${port}`) {
        response.writeHead(403).end();
        return;
      }
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      await handleUiLanguageApi({ request, response, requestUrl, stateDirectory: options.state });
      return;
    }
    if (requestUrl.pathname === '/api/repository-sync') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      await handleRepositorySyncApi(request, response, { hub, readJsonBody, secureHeaders });
      return;
    }
    if (requestUrl.pathname === '/api/diff-cache') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        let payload;
        if (request.method === 'GET') payload = await diffCache.stats();
        else if (request.method === 'DELETE')
          payload = { cleared: await diffCache.clear(), ...(await diffCache.stats()) };
        else {
          response.writeHead(405).end();
          return;
        }
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(500, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/localisation-files' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const files = await listLocalisationFiles(options.repo);
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify({ files }));
      } catch (error) {
        response.writeHead(500, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (
      request.method === 'GET' &&
      ['/api/deleted-branches', '/api/deleted-branches/document'].includes(requestUrl.pathname)
    ) {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const route = `${requestUrl.pathname}${requestUrl.search}`;
        const payload = await hub.authRequest(route, { method: 'GET' });
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(502, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/localisation-key-index' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const index = await getLocalisationKeyIndex(options.repo);
        if (index !== keyIndexSnapshot) {
          keyIndexSnapshot = index;
          keyIndexTag = `"${crypto.randomUUID()}"`;
        }
        secureHeaders(response, 'application/json; charset=utf-8');
        response.setHeader('ETag', keyIndexTag);
        if (request.headers['if-none-match'] === keyIndexTag) {
          response.writeHead(304).end();
          return;
        }
        response.end(JSON.stringify(index));
      } catch (error) {
        response.writeHead(500, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/localisation-file-diagnostics' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const payload = await inspectLocalisationFile(options.repo, requestUrl.searchParams.get('path') ?? '');
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname.startsWith('/api/spelling/')) {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      if (!['GET', 'PUT'].includes(request.method)) {
        response.writeHead(405).end();
        return;
      }
      try {
        const body = request.method === 'GET' ? undefined : await readJsonBody(request, 128 * 1024);
        const fetchRemote = () =>
          hub.authRequest(requestUrl.pathname, {
            method: request.method,
            body: body === undefined ? undefined : JSON.stringify(body),
          });
        if (
          request.method === 'GET' &&
          requestUrl.pathname === '/api/spelling/dictionary' &&
          !spellingDictionaryPromise
        ) {
          spellingDictionaryPromise = fetchRemote().catch((error) => {
            spellingDictionaryPromise = null;
            throw error;
          });
        }
        const payload =
          request.method === 'GET' && requestUrl.pathname === '/api/spelling/dictionary'
            ? await spellingDictionaryPromise
            : await fetchRemote();
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(502, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/bootstrap') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const requested = requestUrl.searchParams.get('path') ?? '';
        const absolutePath = path.resolve(options.repo, requested);
        const englishReadOnly = requestUrl.searchParams.get('readonly') === 'english';
        const relativePath = englishReadOnly
          ? normaliseEnglishPath(options.repo, absolutePath)
          : normaliseTrackedPath(options.repo, absolutePath);
        const ticketId = requestUrl.searchParams.get('ticket') ?? '';
        const ticketBootstrap = !englishReadOnly && ticketId ? await hub.ticketBootstrap(ticketId, relativePath) : null;
        let text;
        if (englishReadOnly && requestUrl.searchParams.get('commit')) {
          const commit = requestUrl.searchParams.get('commit');
          if (!/^[0-9a-f]{40,64}$/iu.test(commit)) throw new Error('Invalid English commit');
          const shown = runGitSync(['show', `${commit}:${relativePath}`], {
            cwd: options.repo,
            encoding: 'utf8',
            windowsHide: true,
            maxBuffer: 16 * 1024 * 1024,
          });
          if (shown.status !== 0) throw new Error('English file is unavailable in the selected commit');
          text = withoutUtf8Bom(shown.stdout);
        } else {
          text = englishReadOnly
            ? withoutUtf8Bom(await fsPromises.readFile(absolutePath, 'utf8'))
            : (ticketBootstrap?.text ?? withoutUtf8Bom(await readTrackedTextFile(options.repo, absolutePath)));
        }
        if (!englishReadOnly && requestUrl.searchParams.get('workspace') !== '1') {
          await writeLastReview(options, {
            schema: 1,
            path: absolutePath,
            relativePath,
            ticket: ticketBootstrap?.ticket?.id ?? '',
            updatedAt: new Date().toISOString(),
          }).catch(() => {});
        }
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(
          JSON.stringify({
            path: absolutePath,
            relativePath,
            workspace: options.workspace,
            ticket: ticketBootstrap?.ticket ?? null,
            user: options.user,
            color: options.color,
            readOnly: englishReadOnly,
            textBase64: Buffer.from(text, 'utf8').toString('base64'),
          }),
        );
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(
          JSON.stringify({
            error: error.message || 'Файл не входит в поддерживаемые папки localisation текущего репозитория.',
          }),
        );
      }
      return;
    }
    if (requestUrl.pathname === '/api/git-history/head' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const requested = requestUrl.searchParams.get('path') ?? '';
        normaliseTrackedPath(options.repo, path.resolve(options.repo, requested));
        const headCommit = await hub.currentGitCommitAsync();
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify({ headCommit }));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/git-history' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const requested = requestUrl.searchParams.get('path') ?? '';
        const absolutePath = path.resolve(options.repo, requested);
        const relativePath = normaliseTrackedPath(options.repo, absolutePath);
        const headCommit = await hub.currentGitCommitAsync();
        const payload = listFileHistory(options.repo, relativePath, {
          headCommit,
          offset: Number(requestUrl.searchParams.get('offset') ?? 0),
          limit: Number(requestUrl.searchParams.get('limit') ?? 50),
        });
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify({ ...payload, headCommit }));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/git-history/diff' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const requested = requestUrl.searchParams.get('path') ?? '';
        const absolutePath = path.resolve(options.repo, requested);
        const relativePath = normaliseTrackedPath(options.repo, absolutePath);
        const fromCommit = requestUrl.searchParams.get('from') ?? requestUrl.searchParams.get('commit') ?? '';
        const toCommit = requestUrl.searchParams.get('to') ?? 'HEAD';
        const fromPath =
          requestUrl.searchParams.get('fromPath') ?? requestUrl.searchParams.get('historicalPath') ?? relativePath;
        const toPath = requestUrl.searchParams.get('toPath') ?? relativePath;
        const headCommit = await hub.currentGitCommitAsync();
        const selectedFrom = fromCommit === 'HEAD' ? headCommit : fromCommit;
        const selectedTo = toCommit === 'HEAD' ? headCommit : toCommit;
        const cacheKey = JSON.stringify([
          path.resolve(options.repo),
          headCommit,
          relativePath,
          fromCommit,
          fromPath,
          toCommit,
          toPath,
        ]);
        const payload = await diffCache.getOrCreate('git-history-diff', cacheKey, async () =>
          fileHistoryDiff(options.repo, relativePath, selectedFrom, fromPath, selectedTo, toPath),
        );
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(
          JSON.stringify({
            ...payload,
            baseText: undefined,
            headText: undefined,
            baseBase64: Buffer.from(payload.baseText, 'utf8').toString('base64'),
            headBase64: Buffer.from(payload.headText, 'utf8').toString('base64'),
          }),
        );
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/localisation-audit' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const requested = requestUrl.searchParams.get('path') ?? '';
        const prepared = await prepareLocalisationAudit(options.repo, requested);
        let payload = await diffCache.get('localisation-audit', prepared.cacheKey);
        if (payload === undefined) {
          payload = prepared.create();
          await diffCache.set('localisation-audit', prepared.cacheKey, payload).catch(() => false);
        }
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/training' && request.method === 'PUT') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const body = await readJsonBody(request);
        const payload = await hub.authRequest('/api/auth/training', {
          method: 'PUT',
          body: JSON.stringify(body),
        });
        hub.updateIdentity(payload.user);
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/events' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const after = encodeURIComponent(requestUrl.searchParams.get('after') ?? '0');
        const payload = await hub.authRequest(`/api/events?after=${after}&limit=500`, { method: 'GET' });
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(502, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (
      await handleTicketReviewApi({
        request,
        requestUrl,
        response,
        authorised: () => tokenMatches(bearerToken(request), token),
        hub,
        options,
        readJsonBody,
        secureHeaders,
      })
    )
      return;
    if (requestUrl.pathname === '/api/english-open' && request.method === 'POST') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const body = await readJsonBody(request);
        const payload = await hub.englishOriginal(body.key ?? '', body.ticket ?? '');
        const match = payload.matches?.[0];
        if (!match) throw new Error('В английской локализации этот ключ не найден.');
        await options.reviewOpen(match.file, {
          readOnly: 'english',
          commit: payload.commit,
          pair: String(body.pair ?? ''),
          line: match.line,
        });
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify({ file: match.file, line: match.line }));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/key-replacements/preview' && request.method === 'POST') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const body = await readJsonBody(
          request,
          MAX_KEY_REPLACEMENT_REQUEST_BYTES,
          'Общий размер запроса замены превышает 1 МиБ.',
        );
        const payload = await hub.keyReplacementWorkflow.preview(
          body.input ?? '',
          body.language ?? 'russian',
          body.mode ?? 'classic',
        );
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/key-replacements/apply' && request.method === 'POST') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const body = await readJsonBody(
          request,
          MAX_KEY_REPLACEMENT_REQUEST_BYTES,
          'Общий размер запроса замены превышает 1 МиБ.',
        );
        const payload = await hub.keyReplacementWorkflow.apply(
          body.input ?? '',
          body.files,
          body.language ?? 'russian',
          body.mode ?? 'classic',
        );
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(409, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    if (requestUrl.pathname === '/api/english-original' && request.method === 'GET') {
      if (!tokenMatches(bearerToken(request), token)) {
        response.writeHead(401).end();
        return;
      }
      try {
        const payload = await hub.englishOriginal(
          requestUrl.searchParams.get('key') ?? '',
          requestUrl.searchParams.get('ticket') ?? '',
        );
        secureHeaders(response, 'application/json; charset=utf-8');
        response.end(JSON.stringify(payload));
      } catch (error) {
        response.writeHead(400, { 'Content-Type': 'application/json; charset=utf-8' });
        response.end(JSON.stringify({ error: error.message }));
      }
      return;
    }
    const asset = STATIC_FILES.get(requestUrl.pathname);
    if (!asset) {
      response.writeHead(404).end();
      return;
    }
    try {
      const [name, type] = asset;
      const body = await fsPromises.readFile(path.join(webRoot, name));
      secureHeaders(response, type);
      response.end(body);
    } catch {
      response.writeHead(503, { 'Content-Type': 'text/plain; charset=utf-8' });
      response.end('Review application assets are not built.');
    }
  });
  const websocketServer = new WebSocketServer({ noServer: true, maxPayload: MAX_MESSAGE_BYTES });
  const closeForSession = (websocket) => websocket.close(REVIEW_SESSION_CLOSED, 'Hub session ended');
  const onReviewAccessLost = () => {
    cli.clear();
    for (const websocket of websocketServer.clients) closeForSession(websocket);
  };
  hub.onReviewAccessLost = onReviewAccessLost;
  server.on('upgrade', (request, socket, head) => {
    const { token } = endpoint;
    const address = server.address();
    const port = typeof address === 'object' && address ? address.port : 0;
    let requestUrl;
    try {
      requestUrl = new URL(request.url ?? '/', `http://127.0.0.1:${port}`);
    } catch {
      socket.destroy();
      return;
    }
    const correctOrigin = request.headers.origin === `http://127.0.0.1:${port}`;
    if (
      !requestIsLoopback(request, port) ||
      requestUrl.pathname !== '/review-socket' ||
      !correctOrigin ||
      !tokenMatches(requestUrl.searchParams.get('token'), token)
    ) {
      socket.destroy();
      return;
    }
    websocketServer.handleUpgrade(request, socket, head, (websocket) => {
      websocket.on('error', () => {});
      if (hub.reviewAccess === 'denied') {
        closeForSession(websocket);
        return;
      }
      if (websocket.readyState !== WebSocket.OPEN) return;
      if (requestUrl.searchParams.get('multiplex') === '1') {
        attachReviewMultiplexer(websocket, hub, (channel) => new ReviewClient(channel, hub));
        return;
      }
      const client = new ReviewClient(websocket, hub);
      if (!hub.attachAuthenticatedClient(client)) websocket.close(1013, 'Too many local clients');
    });
  });
  const closeServer = async () => {
    cli.close();
    reviewHost.close();
    if (hub.onReviewAccessLost === onReviewAccessLost) hub.onReviewAccessLost = null;
    localisationAssistant.close();
    for (const client of websocketServer.clients) client.terminate();
    websocketServer.close();
    if (server.listening) await new Promise((resolve) => server.close(resolve));
  };
  let discoveryPath;
  let removeHostEndpoint;
  try {
    await listenReviewEndpoint(server, endpoint);
    if (options.reviewHostDirectory) {
      removeHostEndpoint = await publishReviewHostEndpoint(options.reviewHostDirectory, endpoint);
    }
    discoveryPath = await writeDiscovery(options, {
      schema: 1,
      pid: process.pid,
      origin: `http://127.0.0.1:${endpoint.port}`,
      token: endpoint.token,
      repository: options.repo,
      workspace: options.workspace,
    });
  } catch (error) {
    await removeHostEndpoint?.().catch(() => {});
    await closeServer();
    throw error;
  }
  const { port, token } = endpoint;
  const open = async (requestedPath, openOptions = {}) => {
    await hub.requireReviewAccess?.();
    const absolutePath = path.resolve(options.repo, requestedPath);
    if (openOptions.readOnly === 'english') {
      normaliseEnglishPath(options.repo, absolutePath);
    } else {
      normaliseTrackedPath(options.repo, absolutePath);
      await readTrackedTextFile(options.repo, absolutePath);
    }
    const moduleDirectory = path.dirname(fileURLToPath(import.meta.url));
    const candidates = [
      process.env.EAW_HUB_REVIEW_HOST,
      path.resolve(moduleDirectory, '..', '..', '..', 'dist', 'EawReview', 'EaWReview.exe'),
      path.resolve(moduleDirectory, '..', '..', '..', 'review', 'EaWReview.exe'),
    ].filter(Boolean);
    const host = candidates.find((candidate) => fs.existsSync(candidate));
    if (!host) throw new Error('EaWReview.exe is missing');
    const hash = new URLSearchParams({ token, path: absolutePath });
    for (const [name, value] of Object.entries(openOptions))
      if (value !== undefined && value !== '') hash.set(name, String(value));
    await reviewHost.open(host, `http://127.0.0.1:${port}`, hash);
  };
  return {
    discoveryPath,
    open,
    async close() {
      await removeHostEndpoint?.().catch(() => {});
      await closeServer();
      await fsPromises.rm(discoveryPath, { force: true }).catch(() => {});
    },
  };
}
