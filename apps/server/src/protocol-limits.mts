import { Buffer } from 'node:buffer';
import {
  MAX_MESSAGE_BYTES,
  MAX_SOCKET_BUFFERED_BYTES,
  TRACKED_PATH_PATTERN,
} from '../../../packages/shared/src/constants.mts';

const MAX_CONTROL_STRING_BYTES = 4096;
const INBOUND_BURST_BYTES = 16 * 1024 * 1024;
// Frames waiting in a socket's queue (behind CRDT validation or a disk write) are
// held in memory before the inbound budget sees them, so they are bounded separately.
export const MAX_QUEUED_INBOUND_BYTES = 2 * MAX_MESSAGE_BYTES;
// Across all sockets: each socket's cap alone would let one account's 32 connections
// queue far more than the container's memory.
export const MAX_TOTAL_QUEUED_INBOUND_BYTES = 64 * 1024 * 1024;
const INBOUND_REFILL_BYTES_PER_SECOND = 1024 * 1024;
const INBOUND_UPDATE_BURST = 100;
const INBOUND_UPDATE_REFILL_PER_SECOND = 20;
const SOCKET_OPEN = 1; // WebSocket.OPEN

export interface InboundBudget {
  bytes: number;
  updates: number;
  updatedAt: number;
}

interface BackpressureSocket {
  readyState: number;
  bufferedAmount: number;
  close(code: number, reason: string): void;
  send(value: string | Uint8Array, options?: unknown, callback?: (error?: Error) => void): void;
  once?(event: 'close', handler: () => void): void;
  off?(event: 'close', handler: () => void): void;
}

export class ProtocolLimitError extends Error {
  closeCode: number;

  constructor(message: string, closeCode = 1008) {
    super(message);
    this.closeCode = closeCode;
  }
}

export function byteLength(value: unknown): number {
  if (typeof value === 'string') return Buffer.byteLength(value, 'utf8');
  if (value === null || typeof value !== 'object') return 0;
  const sized = value as { byteLength?: unknown; length?: unknown };
  return Number(sized.byteLength ?? sized.length ?? 0);
}

export function controlledString(
  value: unknown,
  label: string,
  maximumBytes = MAX_CONTROL_STRING_BYTES,
  { required = false }: { required?: boolean } = {},
): string {
  const result = String(value ?? '');
  if ((required && !result) || /[\u0000-\u001f\u007f]/u.test(result) || byteLength(result) > maximumBytes) {
    throw new ProtocolLimitError(`${label} is missing or exceeds the protocol limit`);
  }
  return result;
}

export function controlledText(
  value: unknown,
  label: string,
  maximumBytes: number,
  { required = false }: { required?: boolean } = {},
): string {
  const result = String(value ?? '');
  if (
    (required && !result) ||
    /[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/u.test(result) ||
    byteLength(result) > maximumBytes
  ) {
    throw new ProtocolLimitError(`${label} is missing or exceeds the protocol limit`);
  }
  return result;
}

export function validDocumentId(documentId: string): boolean {
  if (!documentId || byteLength(documentId) > 1024 || /[\u0000-\u001f\u007f\\]/u.test(documentId)) return false;
  const separator = documentId.indexOf(':');
  if (separator < 1 || separator > 255 || documentId.indexOf(':', separator + 1) >= 0) return false;
  const workspace = documentId.slice(0, separator);
  const relativePath = documentId.slice(separator + 1);
  if (
    workspace.startsWith('.') ||
    workspace.startsWith('-') ||
    workspace.endsWith('.') ||
    workspace.includes('..') ||
    workspace.includes('@{')
  )
    return false;
  if (!TRACKED_PATH_PATTERN.test(relativePath) || relativePath.includes('//')) return false;
  return !relativePath.split('/').some((part) => !part || part === '.' || part === '..');
}

type OutboundFrame = { value: string | Uint8Array; options?: unknown; bytes: number };
const deferredStartup = new WeakMap<BackpressureSocket, { frames: OutboundFrame[]; bytes: number }>();
const MAX_DEFERRED_STARTUP_BYTES = 48 * 1024 * 1024;
// Queue large startup pairs well below MAX_SOCKET_BUFFERED_BYTES so concurrent
// room broadcasts arriving while deflate runs do not overflow bufferedAmount.
const STARTUP_QUEUE_THRESHOLD_BYTES = 1024 * 1024;
let deferredStartupBytes = 0;

// ws counts the entire uncompressed frame while deflate is running. If two
// valid startup frames are large, send them in order and hold subsequent room
// updates until the second frame is sent.
export function sendDocumentSnapshot(socket: BackpressureSocket, update: Uint8Array, snapshot: string): boolean {
  const bytes = byteLength(snapshot);
  if (bytes > MAX_MESSAGE_BYTES || socket.readyState !== SOCKET_OPEN) {
    if (socket.readyState === SOCKET_OPEN) socket.close(1013, 'Client is too slow');
    return false;
  }
  if (socket.bufferedAmount + update.byteLength + bytes <= STARTUP_QUEUE_THRESHOLD_BYTES) {
    return sendWithBackpressure(socket, update, { binary: true }) && sendWithBackpressure(socket, snapshot);
  }
  if (
    update.byteLength > MAX_MESSAGE_BYTES ||
    socket.bufferedAmount + update.byteLength > MAX_SOCKET_BUFFERED_BYTES ||
    deferredStartupBytes + bytes > MAX_DEFERRED_STARTUP_BYTES
  ) {
    socket.close(1013, 'Client is too slow');
    return false;
  }
  const queue = { frames: [{ value: snapshot, bytes }] as OutboundFrame[], bytes };
  deferredStartup.set(socket, queue);
  deferredStartupBytes += bytes;
  const clear = () => {
    deferredStartupBytes -= queue.bytes;
    queue.bytes = 0;
    queue.frames.length = 0;
    deferredStartup.delete(socket);
    socket.off?.('close', clear);
  };
  function advance(error?: Error) {
    if (deferredStartup.get(socket) !== queue) return;
    if (error || socket.readyState !== SOCKET_OPEN) {
      clear();
      return;
    }
    const frame = queue.frames.shift();
    if (!frame) {
      clear();
      return;
    }
    queue.bytes -= frame.bytes;
    deferredStartupBytes -= frame.bytes;
    socket.send(frame.value, frame.options, advance);
  }
  socket.once?.('close', clear);
  socket.send(update, { binary: true }, advance);
  return true;
}

export function sendWithBackpressure(
  socket: BackpressureSocket,
  value: string | Uint8Array,
  options: unknown = undefined,
): boolean {
  if (socket.readyState !== SOCKET_OPEN) return false;
  const outgoingBytes = byteLength(value);
  const deferred = deferredStartup.get(socket);
  // Include overhead so a series of tiny frames still consumes queue budget.
  const queuedBytes = outgoingBytes + 1024;
  if (
    outgoingBytes > MAX_MESSAGE_BYTES ||
    (deferred
      ? deferred.bytes + queuedBytes > MAX_SOCKET_BUFFERED_BYTES ||
        deferredStartupBytes + queuedBytes > MAX_DEFERRED_STARTUP_BYTES
      : socket.bufferedAmount + outgoingBytes > MAX_SOCKET_BUFFERED_BYTES)
  ) {
    socket.close(1013, 'Client is too slow');
    return false;
  }
  if (deferred) {
    deferred.frames.push({ value, options, bytes: queuedBytes });
    deferred.bytes += queuedBytes;
    deferredStartupBytes += queuedBytes;
  } else socket.send(value, options);
  return true;
}

export function createInboundBudget(): InboundBudget {
  return { bytes: INBOUND_BURST_BYTES, updates: INBOUND_UPDATE_BURST, updatedAt: Date.now() };
}

export function consumeInboundBudget(socket: { inboundBudget: InboundBudget }, bytes: number, isUpdate: boolean): void {
  const now = Date.now();
  const elapsed = Math.max(0, now - socket.inboundBudget.updatedAt) / 1000;
  socket.inboundBudget.bytes = Math.min(
    INBOUND_BURST_BYTES,
    socket.inboundBudget.bytes + elapsed * INBOUND_REFILL_BYTES_PER_SECOND,
  );
  socket.inboundBudget.updates = Math.min(
    INBOUND_UPDATE_BURST,
    socket.inboundBudget.updates + elapsed * INBOUND_UPDATE_REFILL_PER_SECOND,
  );
  socket.inboundBudget.updatedAt = now;
  if (bytes > socket.inboundBudget.bytes || (isUpdate && socket.inboundBudget.updates < 1)) {
    throw new ProtocolLimitError('Document update rate exceeded the server limit', 1008);
  }
  socket.inboundBudget.bytes -= bytes;
  if (isUpdate) socket.inboundBudget.updates -= 1;
}
