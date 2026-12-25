/**
 * Cloud bridge client checks against fake WebSocket / fetch / XHR / Tauri IPC and a manual clock.
 * Run: `npx esbuild src/store/cloudBridge.test.ts --bundle --platform=node --format=esm | node --input-type=module`
 */
import type { DatabaseSchemaDto } from '../types/netdb';

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`FAIL: ${msg}`);
}

// --- Fake environment (installed before the store module is evaluated) --------------------------

const realSetTimeout = globalThis.setTimeout;
/** Lets pending promises (fetch stubs, crypto.subtle) finish without moving the fake clock. */
const flush = (): Promise<void> => new Promise((r) => realSetTimeout(r, 10));

interface FakeTimer {
  at: number;
  fn: () => void;
  every: number | null;
}
let nowMs = 0;
let nextTimerId = 1;
const timers = new Map<number, FakeTimer>();
const addTimer = (fn: () => void, ms: number, every: number | null): number => {
  timers.set(nextTimerId, { at: nowMs + ms, fn, every });
  return nextTimerId++;
};
async function advance(ms: number): Promise<void> {
  const end = nowMs + ms;
  for (;;) {
    const due = [...timers].filter(([, x]) => x.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
    if (!due) break;
    const [id, timer] = due;
    nowMs = timer.at;
    if (timer.every === null) timers.delete(id);
    else timer.at += timer.every;
    timer.fn();
    await flush();
  }
  nowMs = end;
}

type Json = Record<string, unknown>;

class FakeWebSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;
  static all: FakeWebSocket[] = [];
  readyState = 0;
  bufferedAmount = 0;
  sent: Json[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  constructor(
    readonly url: string,
    readonly protocols: string[],
  ) {
    FakeWebSocket.all.push(this);
  }
  send(text: string): void {
    this.sent.push(JSON.parse(text) as Json);
  }
  close(): void {
    this.readyState = 3;
  }
  async open(): Promise<void> {
    this.readyState = 1;
    this.onopen?.();
    await flush();
  }
  receive(msg: Json): void {
    this.onmessage?.({ data: JSON.stringify(msg) });
  }
  drop(code: number, reason = ''): void {
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }
  ofType(type: string): Json[] {
    return this.sent.filter((m) => m.type === type);
  }
}

class FakeXhr {
  static last: FakeXhr | null = null;
  method = '';
  url = '';
  status = 0;
  headers: Record<string, string> = {};
  body: unknown = null;
  upload: { onprogress: ((ev: { loaded: number; total: number }) => void) | null } = { onprogress: null };
  onload: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onabort: (() => void) | null = null;
  constructor() {
    FakeXhr.last = this;
  }
  open(method: string, url: string): void {
    this.method = method;
    this.url = url;
  }
  setRequestHeader(k: string, v: string): void {
    this.headers[k] = v;
  }
  send(body: unknown): void {
    this.body = body;
  }
  abort(): void {
    this.onabort?.();
  }
  finish(status: number): void {
    this.status = status;
    this.onload?.();
  }
}

interface FetchCall {
  method: string;
  path: string;
  body: Json;
  auth: string | null;
}
const fetchCalls: FetchCall[] = [];
let respond: (call: FetchCall) => { status: number; body: unknown } = () => ({ status: 200, body: {} });
const ipcCalls: string[] = [];
const storage = new Map<string, string>();
const localStorage = {
  getItem: (k: string): string | null => storage.get(k) ?? null,
  setItem: (k: string, v: string): void => void storage.set(k, v),
  removeItem: (k: string): void => void storage.delete(k),
};

const TOKEN = 'nxc_tok_0123456789abcdef';
const SESSION_KEY = 'nexuscan:cloudBridgeSession:v1';
storage.set(
  SESSION_KEY,
  JSON.stringify({
    version: 1,
    cloudBaseUrl: 'https://cloud.test',
    autoConnect: true,
    sessionToken: 'user-session',
    selectedProjectId: 'proj-1',
    bridgeToken: TOKEN,
    deviceId: 'dev-1',
    streamId: 'dev-1',
    desiredHz: 20,
  }),
);

const define = (name: string, value: unknown): void => {
  Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
};
define('localStorage', localStorage);
define('window', globalThis);
define('location', { hostname: 'bench', protocol: 'http:', search: '', href: 'http://bench/' });
define('addEventListener', () => undefined);
define('removeEventListener', () => undefined);
define('__TAURI_INTERNALS__', {
  invoke: (cmd: string): Promise<null> => {
    ipcCalls.push(cmd);
    return Promise.resolve(null);
  },
  transformCallback: () => 0,
});
define('requestAnimationFrame', () => 0);
define('BroadcastChannel', undefined); // An open channel would keep node running.
define('WebSocket', FakeWebSocket);
define('XMLHttpRequest', FakeXhr);
define('setTimeout', (fn: () => void, ms = 0) => addTimer(fn, ms, null));
define('setInterval', (fn: () => void, ms = 0) => addTimer(fn, ms, ms));
define('clearTimeout', (id: number) => void timers.delete(id));
define('clearInterval', (id: number) => void timers.delete(id));
Date.now = () => 1_800_000_000_000 + nowMs;
define('fetch', async (url: string, init: RequestInit = {}) => {
  const call: FetchCall = {
    method: init.method ?? 'GET',
    path: url.replace('https://cloud.test', ''),
    body: typeof init.body === 'string' ? (JSON.parse(init.body) as Json) : {},
    auth: (init.headers as Record<string, string> | undefined)?.Authorization ?? null,
  };
  fetchCalls.push(call);
  const res = respond(call);
  return { ok: res.status < 400, status: res.status, statusText: '', json: async () => res.body };
});

const { cloudBridgeStore } = await import('./cloudBridgeStore');
const { databaseStore } = await import('./databaseStore');
const { telemetryStore } = await import('./telemetryStore');
const { version } = await import('../../package.json');

const lastWs = (): FakeWebSocket => FakeWebSocket.all[FakeWebSocket.all.length - 1];
const countWs = (): number => FakeWebSocket.all.length;

const makeSchema = (name: string): DatabaseSchemaDto => ({
  info: { name, version: '1', format: 'dbc', sourceEncoding: 'utf-8', messageCount: 0, signalCount: 0, diagnostics: [] },
  messages: [],
  signals: [],
  ecus: [],
}) as unknown as DatabaseSchemaDto;

// SHA-256("abc") from FIPS 180-2; bytes >= 0x80 prove that raw bytes are hashed, not UTF-8 text.
const ABC_SHA = 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad';
const LATIN1_BASE64 = btoa('\u00b0C');
const latin1Digest = await crypto.subtle.digest('SHA-256', new Uint8Array([0xb0, 0x43]));
const LATIN1_SHA = Array.from(new Uint8Array(latin1Digest), (b) => b.toString(16).padStart(2, '0')).join('');

// --- 1. Token transport, HELLO, known -> no schema ----------------------------------------------

databaseStore.setBusSchema(0, makeSchema('A'), btoa('abc'));
cloudBridgeStore.initializeLifecycle();
await flush();
let ws = lastWs();
assert(!ws.url.includes('nxc_tok_') && !ws.url.includes('token='), 'token is not in the URL');
assert(ws.url === 'wss://cloud.test/api/bridge/ws?streamId=dev-1', `bridge URL: ${ws.url}`);
assert(
  JSON.stringify(ws.protocols) === JSON.stringify(['nexuscan.bridge.v1', `bearer.${TOKEN}`]),
  'token travels as a subprotocol',
);
await ws.open();
assert(ws.sent[0]?.type === 'BRIDGE_HELLO', 'HELLO is the first frame');
assert(ws.sent[0].schemaSha256 === ABC_SHA, 'HELLO carries the SHA of the raw file');
assert(ws.sent[0].appVersion === version, 'HELLO carries the real app version');
assert(ws.ofType('TELEMETRY_SNAPSHOT').length > 0, 'telemetry does not wait for the ACK');
ws.receive({ type: 'SCHEMA_ACK', status: 'known', dbcVersionId: 'v1' });
await advance(10_000);
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 0, 'known -> schema never sent');
assert(cloudBridgeStore.getState().schemaAckStatus === 'known', 'known is reported');

// --- 2. Schema change during the session --------------------------------------------------------

databaseStore.setBusSchema(1, null);
await flush();
assert(ws.ofType('BRIDGE_HELLO').length === 1, 'unrelated bus change -> no new HELLO');

databaseStore.setBusSchema(0, makeSchema('B'), LATIN1_BASE64);
await flush();
assert(ws.ofType('BRIDGE_HELLO')[1]?.schemaSha256 === LATIN1_SHA, 'schema change -> HELLO with the new SHA');
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 0, 'schema waits for the ACK');
ws.receive({ type: 'SCHEMA_ACK', status: 'upload_required', dbcVersionId: null });
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 1, 'upload_required -> schema sent once');
await advance(10_000);
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 1, 'no second upload after the timeout');

// Merged files / unknown bytes -> null SHA; a change while a HELLO is in flight is serialized.
databaseStore.setBusSchema(0, makeSchema('merged'));
await flush();
databaseStore.setBusSchema(0, makeSchema('C'), btoa('abc'));
await flush();
assert(ws.ofType('BRIDGE_HELLO').length === 3, 'only one HELLO in flight');
assert(ws.ofType('BRIDGE_HELLO')[2].schemaSha256 === null, 'unknown source -> null SHA');
ws.receive({ type: 'SCHEMA_ACK', status: 'upload_required', dbcVersionId: null });
await flush();
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 1, 'superseded schema is not uploaded');
assert(ws.ofType('BRIDGE_HELLO')[3]?.schemaSha256 === ABC_SHA, 'newest schema gets its own HELLO');

// --- 3. ACK timeout, late ACK, full buffer -------------------------------------------------------

await advance(2_900);
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 1, 'still waiting before 3 s');
await advance(200);
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 2, 'no ACK within 3 s -> schema sent');
databaseStore.setBusSchema(0, makeSchema('D'), btoa('abc'));
await flush();
ws.receive({ type: 'SCHEMA_ACK', status: 'known', dbcVersionId: 'late' });
assert(cloudBridgeStore.getState().schemaAckStatus !== 'known', 'late ACK does not answer the newer HELLO');
ws.bufferedAmount = 1_000_000;
ws.receive({ type: 'SCHEMA_ACK', status: 'upload_required', dbcVersionId: null });
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 2, 'full buffer -> nothing sent');
ws.bufferedAmount = 0;
await advance(3_100);
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 3, 'schema is retried after the buffer drains');

// --- 4. Reconnect: old timers and sockets do not touch the new one ------------------------------

databaseStore.setBusSchema(0, makeSchema('E'), btoa('abc'));
await flush(); // HELLO in flight, its 3 s timer is armed
const oldWs = ws;
const callsBeforeDrop = fetchCalls.length;
oldWs.drop(1006);
await advance(1_000);
ws = lastWs();
assert(ws !== oldWs, '1006 -> reconnects');
assert(fetchCalls.length === callsBeforeDrop, '1006 -> no token is minted');
await advance(2_500);
await ws.open();
await advance(1_000);
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 0, 'old ACK timer does not fire on the new socket');
oldWs.receive({ type: 'SCHEMA_ACK', status: 'upload_required', dbcVersionId: null });
assert(ws.ofType('BRIDGE_SCHEMA_UPDATE').length === 0, 'ACK of the old socket is ignored');
ws.receive({ type: 'SCHEMA_ACK', status: 'known', dbcVersionId: 'v1' });

// --- 5. Read-Only Cloud: inbound messages never reach IPC / TX ----------------------------------

const FORBIDDEN = [
  'TX', 'CAN_TX', 'SEND_FRAME', 'TRANSMIT_FRAME', 'PERIODIC_TX', 'ARM_ACTIVE_BUS',
  'CMD_ARM_ACTIVE_BUS', 'UNLOCK_TX', 'cmd_arm_active_bus', 'cmd_send_frame', 'UDS_REQUEST', 'START_CAPTURE',
];
ipcCalls.length = 0;
const stateBefore = cloudBridgeStore.getState();
const sentBefore = ws.sent.length;
const fetchBefore = fetchCalls.length;
for (const type of FORBIDDEN) {
  for (const variant of [type, type.toLowerCase(), type.toUpperCase()]) {
    ws.receive({ type: variant, busId: 0, arbId: 0x123, data: [1, 2, 3], cmd: 'cmd_send_frame', args: {} });
  }
}
await flush();
assert(ipcCalls.length === 0, `forbidden types -> no IPC (${ipcCalls.join()})`);
assert(fetchCalls.length === fetchBefore && ws.sent.length === sentBefore, 'forbidden types -> no request, no reply');
assert(cloudBridgeStore.getState() === stateBefore, 'forbidden types -> state unchanged');

respond = () => ({ status: 200, body: { projects: [] } });
for (const msg of [
  { type: 'SCHEMA_ACK', status: 'upload_required' },
  { type: 'RATE_CONTROL', targetHz: 60, reason: 'x', completeChrono: true },
  { type: 'CAPTURE_STATUS', capturing: true, suspended: true, activeSessionId: 's', activeSessionName: 'n', capturedFramesCount: 5 },
  { type: 'PING', timestampMs: 1 },
  { type: 'PONG', timestampMs: 1 },
  { type: 'BRIDGE_ERROR', code: 'X', message: 'warn' },
  { type: 'WORKSPACE_UPDATED', projectId: 'proj-1', revisionNumber: 2 },
  { type: 'PROJECTS_CHANGED' },
]) {
  ws.receive({ ...msg, cmd: 'cmd_send_frame', txArmed: true });
}
await flush();
assert(ipcCalls.length === 0, `accepted types -> no IPC either (${ipcCalls.join()})`);
assert(cloudBridgeStore.getHeaderSlice().captureSuspended, 'CAPTURE_STATUS.suspended is exposed');

// --- 5b. Chronological frame accounting (desktop-bridge.md 14.2) --------------------------------

let perfMs = performance.now();
performance.now = () => perfMs;
let snapSeq = 1_000;
let ingested = 0;
/** One local snapshot with `n` new frames after `skipped` frames that never reached the UI. */
const localTick = (n: number, skipped = 0): void => {
  ingested += n + skipped;
  snapSeq += 1;
  telemetryStore.ingestSnapshot({
    seq: snapSeq, timestampUs: snapSeq * 1_000, fpsRx: 0, fpsTx: 0, estimatedBusLoadPct: 0,
    // Error frames are part of the index.
    totalFramesRx: ingested - 1, totalFramesTx: 0, totalFramesErr: 1, droppedFrames: 0,
    activeIdsCount: 0, decodedSignalsCount: 0, txPanicLatched: false, buses: [], frames: [],
    recentChronological: Array.from({ length: n }, (_, i) => ({
      timestampUs: snapSeq * 1_000 + i, busId: 0, messageKey: 'STD:0x001', arbId: 1,
      isExtended: false, isFd: false, isTx: false, dlc: 0, rawBytes: [],
    })),
  });
};
const chronoOf = (socket: FakeWebSocket): string => {
  const all = socket.ofType('TELEMETRY_SNAPSHOT');
  const s = all[all.length - 1].snapshot as Json;
  return `${String(s.chronoSeqStart)}+${(s.recentChronological as unknown[]).length} ${String(s.chronoTruncated)}`;
};
const expectChrono = (want: string, msg: string): void =>
  assert(chronoOf(ws) === want, `${msg}: ${chronoOf(ws)} != ${want}`);
const rateControl = (completeChrono: boolean): void =>
  ws.receive({ type: 'RATE_CONTROL', targetHz: 10, reason: 'x', completeChrono });

rateControl(true);
perfMs += 1_000;
localTick(10);
expectChrono('0+10 false', 'first live snapshot');
localTick(400); // Within the 10 Hz interval: accumulated, not sent.
perfMs += 1_000;
localTick(5);
expectChrono('10+405 false', 'completeChrono keeps more than 320 frames');
ws.bufferedAmount = 1_000_000;
perfMs += 1_000;
localTick(3, 2);
expectChrono('10+405 false', 'full socket buffer -> nothing sent');
ws.bufferedAmount = 0;
perfMs += 1_000;
localTick(1);
expectChrono('417+4 true', 'unsent frames and the flag survive a full buffer');
await advance(2_000);
perfMs += 5_000;
await advance(2_000);
expectChrono('421+0 false', 'standby snapshot repeats no frame and does not move the index');
perfMs += 1_000;
localTick(2);
expectChrono('421+2 false', 'live stream continues after standby');
rateControl(false);
perfMs += 1_000;
localTick(400);
expectChrono('503+320 true', 'normal cap is 320');

rateControl(true);
ws.drop(1006);
await advance(5_000);
ws = lastWs();
await ws.open();
expectChrono('823+0 false', 'new socket starts at the current index');
perfMs += 1_000;
localTick(400);
expectChrono('903+320 true', 'completeChrono does not survive a reconnect');
ingested = 1;
perfMs += 1_000;
localTick(4);
expectChrono('1+4 true', 'counter reset is flagged');

// --- 6. Capture over REST -----------------------------------------------------------------------

respond = () => ({ status: 200, body: { captureStatus: {} } });
await cloudBridgeStore.setCloudCapture('START_CAPTURE');
const capture = fetchCalls[fetchCalls.length - 1];
assert(
  capture.path === '/api/live/dev-1/capture' && capture.body.action === 'START_CAPTURE' && capture.auth === 'Bearer user-session',
  'capture is started with the user session',
);
respond = () => ({ status: 403, body: { message: 'INSUFFICIENT_ROLE' } });
const denied = await cloudBridgeStore.setCloudCapture('STOP_CAPTURE').then(() => '', (e: Error) => e.message);
assert(denied.includes('viewer'), 'viewer gets the role message');

// --- 7. Recording upload ------------------------------------------------------------------------

const file = new File(['(0.0) can0 123#00'], 'drive.log');
const uploadRoutes = (call: FetchCall): { status: number; body: unknown } =>
  call.path.endsWith('/upload-url')
    ? { status: 201, body: { session: { id: 'rec-1' }, uploadTicket: { uploadUrl: 'https://s3.test/put' } } }
    : { status: 202, body: { session: { id: 'rec-1' }, backgroundQueued: true } };
respond = uploadRoutes;
let upload = cloudBridgeStore.uploadRecording('proj-1', file);
await flush();
let xhr = FakeXhr.last;
assert(xhr !== null && xhr.method === 'PUT' && xhr.url === 'https://s3.test/put', 'file goes to the presigned URL');
assert(xhr?.body === file, 'the File itself is sent, not a copy');
assert(xhr?.headers['Content-Type'] === 'application/octet-stream', 'signed content type');
assert(!('Authorization' in (xhr?.headers ?? {})), 'session token is not sent to storage');
xhr?.upload.onprogress?.({ loaded: 5, total: 10 });
assert(cloudBridgeStore.getState().recordingUpload?.progressPct === 50, 'progress is reported');
xhr?.finish(200);
await upload;
assert(fetchCalls[fetchCalls.length - 1].path === '/api/projects/proj-1/recordings/rec-1/complete', 'upload is completed');
assert(cloudBridgeStore.getState().recordingUpload?.phase === 'done', 'upload done');

upload = cloudBridgeStore.uploadRecording('proj-1', file);
await flush();
cloudBridgeStore.cancelRecordingUpload();
await upload;
assert(cloudBridgeStore.getState().recordingUpload?.phase === 'cancelled', 'upload can be cancelled');
let last = fetchCalls[fetchCalls.length - 1];
assert(last.method === 'DELETE' && last.path === '/api/recordings/rec-1', 'empty session is removed');

upload = cloudBridgeStore.uploadRecording('proj-1', file);
await flush();
xhr = FakeXhr.last;
xhr?.finish(403);
await upload;
assert(cloudBridgeStore.getState().recordingUpload?.phase === 'error', 'storage rejection is an error');

respond = (call) => (call.path.endsWith('/complete') ? { status: 500, body: {} } : uploadRoutes(call));
upload = cloudBridgeStore.uploadRecording('proj-1', file);
await flush();
FakeXhr.last?.finish(200);
await upload;
last = fetchCalls[fetchCalls.length - 1];
assert(last.method !== 'DELETE', 'uploaded bytes are never deleted when complete fails');

// --- 8. Revoked token ---------------------------------------------------------------------------

const wsBeforeRevoke = countWs();
const fetchBeforeRevoke = fetchCalls.length;
ws.drop(4003, 'DEVICE_TOKEN_REVOKED');
await advance(60_000);
assert(fetchCalls.length === fetchBeforeRevoke, '4003 -> no new token is requested');
assert(countWs() === wsBeforeRevoke, '4003 -> no reconnect');
assert(cloudBridgeStore.getState().bridgeToken === null, '4003 -> dead token dropped');
assert(!(storage.get(SESSION_KEY) ?? '').includes(TOKEN), '4003 -> dead token not persisted');

// --- 9. Pairing without login -------------------------------------------------------------------

await cloudBridgeStore.disconnectAndLogout();
await flush();
ipcCalls.length = 0; // The user's own logout writes a local debug event.
const pairInit = { pairingCode: 'NXC-AB12-CD34', pollToken: 'poll-secret', expiresAt: '', expiresInSec: 300 };
let pollStatus = 'pending';
respond = (call) =>
  call.path.endsWith('/pair/request')
    ? { status: 201, body: pairInit }
    : {
        status: 200,
        body:
          pollStatus === 'approved'
            ? { status: 'approved', tokenOnce: 'nxc_tok_paired', projectId: 'proj-9', device: { id: 'dev-9', orgId: 'org-9', name: 'Rig', projectName: 'P9' } }
            : { status: pollStatus, tokenOnce: null, projectId: null, device: null },
      };

let pairing = cloudBridgeStore.startPairing('https://cloud.test');
await flush();
assert(cloudBridgeStore.getState().pairing?.code === 'NXC-AB12-CD34', 'code is shown');
await advance(4_000);
assert(fetchCalls[fetchCalls.length - 1].body.pollToken === 'poll-secret', 'polls every 2 s');
cloudBridgeStore.cancelPairing();
const pollsAtCancel = fetchCalls.length;
await advance(10_000);
await pairing;
assert(fetchCalls.length === pollsAtCancel && cloudBridgeStore.getState().pairing === null, 'cancel stops polling');

pairing = cloudBridgeStore.startPairing('https://cloud.test');
await flush();
pollStatus = 'expired';
await advance(2_000);
await pairing;
assert(cloudBridgeStore.getState().pairing?.status === 'expired', 'expired is reported');

pairing = cloudBridgeStore.startPairing('https://cloud.test');
await flush();
pollStatus = 'approved';
const wsBeforePair = countWs();
await advance(2_000);
await pairing;
assert(countWs() === wsBeforePair + 1, 'approval opens the stream');
ws = lastWs();
assert(ws.url.endsWith('streamId=dev-9') && ws.protocols[1] === 'bearer.nxc_tok_paired', 'stream uses the paired device');
await ws.open();
assert(ws.sent[0].projectId === 'proj-9' && ws.sent[0].deviceId === 'dev-9', 'HELLO carries the paired identity');
assert(cloudBridgeStore.getState().sessionToken === null, 'pairing creates no user session');
const noLogin = await cloudBridgeStore.setCloudCapture('START_CAPTURE').then(() => false, () => true);
assert(noLogin, 'capture needs a signed-in user');
assert(ipcCalls.length === 0, `pairing and streaming -> no IPC (${ipcCalls.join()})`);

cloudBridgeStore.stopLiveStream();
console.log('cloudBridge: all checks passed');
