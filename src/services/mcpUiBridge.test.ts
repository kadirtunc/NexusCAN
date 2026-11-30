/**
 * Dependency-free checks for the MCP UI bridge request handlers (pure; no stores / Tauri).
 * Run: esbuild src/services/mcpUiBridge.test.ts --bundle --platform=node --format=esm | node --input-type=module
 */
import {
  describeUiAction,
  handleUiRequest,
  parseArbId,
  parseNavigateArgs,
  parseTraceIds,
  formatTraceId,
  type UiHost,
} from './mcpUiHandlers';
import { runPanelImport, type PanelImportArgs, type PanelImportDeps } from './simulationPanelImport';
import type { SimulationPanelDto } from '../types/simulation';
import type { UiNotifyLevel, UiRequestDto, UiStateSnapshot, UiView } from '../types/mcp';

function assert(cond: boolean, msg: string): void {
  if (!cond) throw new Error(`FAIL: ${msg}`);
}

const calls: string[] = [];
const known = new Set(['EngineSpeed', 'VehicleSpeed']);
let plotted: string[] = [];
let confirmAnswer = true;

const host: UiHost = {
  getState(): UiStateSnapshot {
    return {
      activeView: 'plotter',
      subTab: null,
      selectedMessage: null,
      plotSignals: plotted,
      traceFilterIds: null,
      activeTraceSession: 'trace-1',
      theme: 'dark',
    };
  },
  navigate(view: UiView, subTab: string | null) {
    calls.push(`navigate:${view}:${subTab ?? ''}`);
  },
  selectMessage(arbId, isExtended, busId) {
    calls.push(`select:${arbId}:${String(isExtended)}:${String(busId)}`);
    return arbId === 0x1a0 ? { found: true, name: 'ENGINE' } : { found: false, name: null };
  },
  setTraceFilter(ids) {
    calls.push(`filter:${ids === null ? 'null' : ids.map(formatTraceId).join(',')}`);
    return ids === null ? null : ids.map(formatTraceId);
  },
  plotSignals(add, remove, clear) {
    if (clear) plotted = [];
    const unknown: string[] = [];
    for (const r of remove) {
      if (!plotted.includes(r)) unknown.push(r);
      plotted = plotted.filter((p) => p !== r);
    }
    for (const a of add) {
      if (!known.has(a)) unknown.push(a);
      else if (!plotted.includes(a)) plotted.push(a);
    }
    return { plotSignals: plotted, unknown };
  },
  async createSimulationPanel(fileName, contentBase64) {
    calls.push(`panel:${fileName}:${contentBase64}`);
    return { panelId: 'car', name: 'Car Instruments', widgetCount: 2 };
  },
  notify(level: UiNotifyLevel, text: string) {
    calls.push(`notify:${level}:${text}`);
  },
  async confirm(title, message, label) {
    calls.push(`confirm:${title}:${message}:${label ?? ''}`);
    return confirmAnswer;
  },
};

function req(kind: string, args: unknown, requestId = 1): UiRequestDto {
  return { requestId, kind, args };
}

async function main(): Promise<void> {
  // arbId / id list parsing
  assert(parseArbId('0x1A0') === 0x1a0, 'arb 0x');
  assert(parseArbId('1a0') === 0x1a0, 'arb bare');
  assert(parseArbId('EXT:0x18FEF100') === 0x18fef100, 'arb ext');
  assert(parseArbId('zz') === null, 'arb invalid');
  assert(parseArbId('0x3FFFFFFF') === null, 'arb too large');
  assert(
    JSON.stringify(parseTraceIds(['0x200', '0x1A0', '1a0'])) ===
      '[{"arbId":416,"isExtended":false},{"arbId":512,"isExtended":false}]',
    'ids dedupe+sort',
  );
  // STD 0x1A0 vs EXT 0x000001A0 stay distinct; > 0x7FF and EXT: prefix are extended
  const mixed = parseTraceIds(['0x1A0', '0x000001A0', '0x18FEF100', 'EXT:0x1A0', 'STD:0x1A0']);
  assert(mixed !== null && mixed.length === 3, 'STD/EXT same value kept distinct + deduped');
  assert(
    JSON.stringify(mixed?.map(formatTraceId)) === '["0x1A0","0x000001A0","0x18FEF100"]',
    'mixed ids formatted STD 3 / EXT 8 digits',
  );
  let stdBig = false;
  try { parseTraceIds(['STD:0x800']); } catch { stdBig = true; }
  assert(stdBig, 'STD prefix with id > 0x7FF rejected');
  assert(parseTraceIds([]) === null && parseTraceIds(null) === null, 'empty -> clear');
  let threw = false;
  try { parseTraceIds(['nope']); } catch { threw = true; }
  assert(threw, 'invalid id throws');

  // navigate validation
  assert(parseNavigateArgs({ view: 'trace' }).subTab === null, 'nav no subtab');
  assert(parseNavigateArgs({ view: 'diagnostics', subTab: 'dtc' }).subTab === 'dtc', 'diag subtab');
  assert(parseNavigateArgs({ view: 'symbols', subTab: 'ecus' }).subTab === 'ecus', 'symbols subtab');
  for (const bad of [
    { view: 'nope' },
    { view: 'diagnostics', subTab: 'bogus' },
    { view: 'symbols', subTab: 'dtc' },
    { view: 'trace', subTab: 'x' },
    { view: 'cloud' },
    'str',
  ]) {
    let t = false;
    try { parseNavigateArgs(bad); } catch { t = true; }
    assert(t, `navigate rejects ${JSON.stringify(bad)}`);
  }

  // dispatch
  let r = await handleUiRequest(host, req('bogus_kind', {}));
  assert(!r.ok && r.error !== null && r.error.includes('unknown'), 'unknown kind');

  r = await handleUiRequest(host, req('navigate', { view: 'diagnostics', subTab: 'nope' }, 2));
  assert(!r.ok && r.requestId === 2, 'navigate invalid subTab -> ok:false');
  assert(!calls.some((c) => c.startsWith('navigate')), 'invalid navigate does not reach host');

  r = await handleUiRequest(host, req('create_simulation_panel', { fileName: '../car.dbc', contentBase64: 'YQ==' }));
  assert(!r.ok && !calls.some((c) => c.startsWith('panel:')), 'invalid DBC name does not reach host');
  r = await handleUiRequest(host, req('create_simulation_panel', { fileName: 'car.dbc', contentBase64: 'YQ==' }));
  assert(r.ok && calls.includes('panel:car.dbc:YQ=='), 'DBC bytes reach Simulation host');

  r = await handleUiRequest(host, req('navigate', { view: 'plotter' }));
  assert(r.ok && JSON.stringify(r.result) === '{"activeView":"plotter","subTab":null}', 'navigate result');

  r = await handleUiRequest(host, req('get_state', undefined));
  assert(r.ok && (r.result as UiStateSnapshot).theme === 'dark', 'get_state');

  r = await handleUiRequest(host, req('select_message', { arbId: '0x1A0', busId: 0 }));
  assert(r.ok && JSON.stringify(r.result) === '{"found":true,"name":"ENGINE"}', 'select found');
  assert(calls.includes('select:416:null:0'), 'select args forwarded');
  r = await handleUiRequest(host, req('select_message', { arbId: '0x7FF' }));
  assert(r.ok && JSON.stringify(r.result) === '{"found":false,"name":null}', 'select not found is ok');
  r = await handleUiRequest(host, req('select_message', { arbId: 5 }));
  assert(!r.ok, 'select non-string arbId');
  r = await handleUiRequest(host, req('select_message', { arbId: '0x1', busId: -1 }));
  assert(!r.ok, 'select negative busId');

  r = await handleUiRequest(host, req('trace_filter', { ids: ['0x1A0', '0x200'] }));
  assert(r.ok && JSON.stringify(r.result) === '{"applied":["0x1A0","0x200"]}', 'trace_filter apply');
  r = await handleUiRequest(host, req('trace_filter', { ids: ['0x1A0', '0x000001A0'] }));
  assert(
    r.ok && JSON.stringify(r.result) === '{"applied":["0x1A0","0x000001A0"]}' && calls.includes('filter:0x1A0,0x000001A0'),
    'trace_filter STD vs EXT preserved end-to-end',
  );
  r = await handleUiRequest(host, req('trace_filter', { ids: null }));
  assert(r.ok && JSON.stringify(r.result) === '{"applied":null}', 'trace_filter clear');
  r = await handleUiRequest(host, req('trace_filter', {}));
  assert(!r.ok, 'trace_filter requires ids');

  r = await handleUiRequest(host, req('plot_signals', { add: ['EngineSpeed', 'Ghost'], remove: ['Nope'] }));
  assert(
    r.ok && JSON.stringify(r.result) === '{"plotSignals":["EngineSpeed"],"unknown":["Nope","Ghost"]}',
    'plot_signals unknown list',
  );
  r = await handleUiRequest(host, req('plot_signals', { clear: true }));
  assert(r.ok && JSON.stringify(r.result) === '{"plotSignals":[],"unknown":[]}', 'plot_signals clear');
  r = await handleUiRequest(host, req('plot_signals', { add: 'EngineSpeed' }));
  assert(!r.ok, 'plot_signals add must be array');

  r = await handleUiRequest(host, req('notify', { level: 'warn', text: 'hello' }));
  assert(r.ok && calls.includes('notify:warn:hello'), 'notify');
  r = await handleUiRequest(host, req('notify', { level: 'fatal', text: 'x' }));
  assert(!r.ok, 'notify bad level');
  r = await handleUiRequest(host, req('notify', { level: 'info', text: '  ' }));
  assert(!r.ok, 'notify empty text');

  r = await handleUiRequest(host, req('confirm', { title: 'T', message: 'M', confirmLabel: 'Go' }));
  assert(r.ok && JSON.stringify(r.result) === '{"confirmed":true}', 'confirm yes');
  confirmAnswer = false;
  r = await handleUiRequest(host, req('confirm', { title: 'T', message: 'M' }));
  assert(r.ok && JSON.stringify(r.result) === '{"confirmed":false}', 'confirm no');
  r = await handleUiRequest(host, req('confirm', { title: 'T' }));
  assert(!r.ok, 'confirm missing message');

  // handler exceptions become ok:false
  const boom: UiHost = { ...host, navigate: () => { throw new Error('boom'); } };
  r = await handleUiRequest(boom, req('navigate', { view: 'trace' }));
  assert(!r.ok && r.error === 'boom', 'host error -> ok:false');

  // activity labels
  assert(describeUiAction('get_state', {}) === null, 'get_state silent');
  assert(describeUiAction('navigate', { view: 'plotter' })?.label === 'Claude → Plotter', 'label navigate');
  assert(describeUiAction('navigate', { view: 'rxtx' })?.label === 'Claude → RX/TX', 'label rxtx');
  assert(describeUiAction('select_message', { arbId: '1a0' })?.label === 'Claude → 0x1A0', 'label select');

  await panelImportTests();

  console.log('mcpUiBridge tests OK');
}

function binding(sig: string, extra: Record<string, unknown> = {}): Record<string, unknown> {
  return { busId: 0, messageKey: 'STD:0x101', messageName: 'ENGINE', arbId: 0x101, isExtended: false, signalName: sig, ...extra };
}

function rawPanel(extra: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    id: 'orig',
    name: 'Dash',
    description: 'd',
    gridCols: 12,
    rowHeightPx: 9999,
    targetDatabaseId: 'db:car.dbc',
    widgets: [
      { id: 'w1', kind: 'gauge', title: 'RPM', accentColor: 'neon', layout: { col: 30, row: 500, w: 40, h: 99 }, binding: binding('Rpm'), config: { min: 0, max: 8000, evil: 1 } },
      { id: 'w2', kind: 'numeric', title: 'Ghost', accentColor: 'cyan', layout: { col: 0, row: 0, w: 4, h: 2 }, binding: binding('Nope'), config: {} },
    ],
    generators: [
      { id: 'g1', enabled: true, binding: binding('Rpm'), waveform: 'sine', min: 0, max: 1, constantValue: 0, frequencyHz: 1 },
    ],
    ...extra,
  };
}

interface FakeState {
  panels: Map<string, SimulationPanelDto>;
  committed: { panel: SimulationPanelDto; replaced: boolean }[];
  warnings: string[];
  dbcCommits: number;
  busy: boolean;
  signals: Set<string> | null;
}

function fakeDeps(s: FakeState, gate?: Promise<void>): PanelImportDeps {
  let n = 0;
  return {
    lock: {
      tryAcquire() {
        if (s.busy) return false;
        s.busy = true;
        return true;
      },
      release() {
        s.busy = false;
      },
    },
    maxPanels: 2,
    getPanel: (id) => s.panels.get(id),
    panelCount: () => s.panels.size,
    async prepareDbc(dbc) {
      if (gate) await gate;
      return {
        databaseId: `db:${dbc.fileName.toLowerCase()}`,
        signalKeys: new Set(['STD:0x101::Rpm']),
        commit() {
          s.dbcCommits += 1;
        },
      };
    },
    databaseExists: () => s.signals !== null,
    signalKeys: () => s.signals,
    commitPanel(panel, replaced) {
      s.panels.set(panel.id, panel);
      s.committed.push({ panel, replaced });
    },
    warn: (t) => s.warnings.push(t),
    newId: (p) => `${p}-${++n}`,
    now: () => '2026-01-01T00:00:00.000Z',
  };
}

function freshState(signals: string[] | null = ['STD:0x101::Rpm']): FakeState {
  return { panels: new Map(), committed: [], warnings: [], dbcCommits: 0, busy: false, signals: signals ? new Set(signals) : null };
}

async function rejects(p: Promise<unknown>, part: string, msg: string): Promise<void> {
  let err = '';
  try { await p; } catch (e) { err = e instanceof Error ? e.message : String(e); }
  assert(err.includes(part), `${msg} (got '${err}')`);
}

async function panelImportTests(): Promise<void> {
  const args = (json: unknown, extra: Partial<PanelImportArgs> = {}): PanelImportArgs => ({
    panelJson: typeof json === 'string' ? json : JSON.stringify(json),
    replacePanelId: null,
    dbc: null,
    ...extra,
  });

  // valid v1 envelope + sanitization + generators forced off
  let s = freshState();
  let res = await runPanelImport(fakeDeps(s), args({ schemaVersion: 1, exportedAt: 'x', panel: rawPanel() }));
  let p = s.committed[0].panel;
  assert(res.widgetCount === 2 && !res.replaced && res.panelId === 'pan-4', `v1 result ${JSON.stringify(res)}`);
  assert(p.gridCols === 24 && p.rowHeightPx === 96, 'gridCols/rowHeight forced');
  assert(p.generators.length === 1 && p.generators.every((g) => g.enabled === false), 'generators disabled');
  assert(p.widgets[0].accentColor === 'steel', 'unknown accent -> steel');
  assert(!('evil' in p.widgets[0].config), 'unknown config key dropped');
  const lay = p.widgets[0].layout;
  assert(lay.col === 23 && lay.row === 399 && lay.w === 1 && lay.h === 48, `layout clamped ${JSON.stringify(lay)}`);
  assert(res.clamped >= 4, `clamped counter ${res.clamped}`);
  assert(p.widgets[0].id !== 'w1' && p.id !== 'orig', 'ids regenerated');
  assert(JSON.stringify(res.unresolvedBindings) === '["Ghost: STD:0x101::Nope"]', `unresolved ${JSON.stringify(res.unresolvedBindings)}`);
  assert(s.warnings.length === 0 && !s.busy, 'no warning when target exists; lock released');

  // bare panel, nothing clamped
  s = freshState();
  res = await runPanelImport(fakeDeps(s), args({ name: 'Bare', widgets: [{ kind: 'led', title: 'L', layout: { col: 0, row: 0, w: 2, h: 2 }, binding: null, config: {} }] }));
  assert(res.clamped === 0 && res.widgetCount === 1 && s.committed[0].panel.name === 'Bare', 'bare panel');
  assert(s.warnings.length === 1, 'target missing from catalog -> warning, not error');
  s = freshState(null);
  res = await runPanelImport(fakeDeps(s), args(rawPanel()));
  assert(res.unresolvedBindings.length === 3 && s.warnings.length === 1, 'no catalog: every binding unresolved, still imported');

  // errors
  s = freshState();
  await rejects(runPanelImport(fakeDeps(s), args('{nope')), 'not valid JSON', 'broken JSON');
  await rejects(runPanelImport(fakeDeps(s), args({ schemaVersion: 2, panel: {} })), 'schemaVersion', 'wrong schemaVersion');
  await rejects(runPanelImport(fakeDeps(s), args({ foo: 1 })), 'neither', 'unknown shape');
  await rejects(runPanelImport(fakeDeps(s), args({ widgets: [{ kind: 'nuke' }] })), 'unsupported kind', 'bad widget kind');
  assert(s.committed.length === 0 && !s.busy, 'failed imports commit nothing and release the lock');

  // replace
  s = freshState();
  const old: SimulationPanelDto = {
    id: 'keep', name: 'Old', description: '', gridCols: 24, rowHeightPx: 42, targetDatabaseId: null,
    widgets: [], generators: [], createdAt: '2020-01-01T00:00:00.000Z', updatedAt: '2020-01-01T00:00:00.000Z',
  };
  s.panels.set('keep', old);
  res = await runPanelImport(fakeDeps(s), args(rawPanel(), { replacePanelId: 'keep' }));
  assert(res.replaced && res.panelId === 'keep', 'replace keeps id');
  p = s.panels.get('keep') as SimulationPanelDto;
  assert(p.createdAt === old.createdAt && p.updatedAt !== old.updatedAt && p.name === 'Dash' && s.panels.size === 1, 'replace keeps createdAt, updates content');
  assert(p.generators.every((g) => !g.enabled), 'replace also forces generators off');
  await rejects(runPanelImport(fakeDeps(s), args(rawPanel(), { replacePanelId: 'missing' })), 'not found', 'replace missing panel');
  assert(s.panels.size === 1, 'missing replace creates no panel');

  // panel capacity
  s = freshState();
  s.panels.set('a', old);
  s.panels.set('b', old);
  await rejects(runPanelImport(fakeDeps(s), args(rawPanel())), 'full', 'panel list full');

  // dbc: target switches to the DBC, bindings resolved from it, committed once
  s = freshState(null);
  res = await runPanelImport(fakeDeps(s), args(rawPanel(), { dbc: { fileName: 'New.dbc', contentBase64: 'YQ==' } }));
  assert(s.dbcCommits === 1 && s.committed[0].panel.targetDatabaseId === 'db:new.dbc', 'dbc committed, target set');
  assert(res.unresolvedBindings.length === 1 && s.warnings.length === 0, 'bindings resolved against provided DBC');

  // concurrent import rejected
  s = freshState();
  let open: () => void = () => undefined;
  const gate = new Promise<void>((r) => { open = r; });
  const first = runPanelImport(fakeDeps(s, gate), args(rawPanel(), { dbc: { fileName: 'a.dbc', contentBase64: 'YQ==' } }));
  await rejects(runPanelImport(fakeDeps(s), args(rawPanel())), 'already in progress', 'second import rejected');
  open();
  await first;
  assert(!s.busy && s.committed.length === 1, 'first import completed, lock released');

  // handler-level validation + describe + export routing
  const seen: PanelImportArgs[] = [];
  const h: UiHost = {
    ...host,
    async importSimulationPanel(a) {
      seen.push(a);
      return { panelId: 'p', name: 'n', widgetCount: 0, replaced: false, unresolvedBindings: [], clamped: 0 };
    },
    exportSimulationPanel(id) {
      if (id === 'none') throw new Error('Simulation panel not found');
      return { schemaVersion: 1, exportedAt: 'x', panel: { ...old, id: id ?? 'active' } };
    },
  };
  let r = await handleUiRequest(h, req('import_simulation_panel', { panelJson: '' }));
  assert(!r.ok && seen.length === 0, 'empty panelJson rejected before host');
  r = await handleUiRequest(h, req('import_simulation_panel', { panelJson: '{}', dbc: { fileName: '../x.dbc', contentBase64: 'YQ==' } }));
  assert(!r.ok && seen.length === 0, 'bad dbc name rejected before host');
  r = await handleUiRequest(h, req('import_simulation_panel', { panelJson: '{}', replacePanelId: 'keep' }));
  assert(r.ok && seen[0].replacePanelId === 'keep' && seen[0].dbc === null, 'import forwarded');
  r = await handleUiRequest(host, req('import_simulation_panel', { panelJson: '{}' }));
  assert(!r.ok && (r.error ?? '').includes('unavailable'), 'import unavailable on bare host');
  r = await handleUiRequest(h, req('export_simulation_panel', {}));
  assert(r.ok && (r.result as { panel: { id: string } }).panel.id === 'active', 'export active panel');
  r = await handleUiRequest(h, req('export_simulation_panel', { panelId: 'keep' }));
  assert(r.ok && (r.result as { panel: { id: string } }).panel.id === 'keep', 'export by panelId');
  r = await handleUiRequest(h, req('export_simulation_panel', { panelId: 'none' }));
  assert(!r.ok && (r.error ?? '').includes('not found'), 'export missing panel error');
  r = await handleUiRequest(h, req('export_simulation_panel', { panelId: 5 }));
  assert(!r.ok, 'export bad panelId type');
  r = await handleUiRequest(host, req('export_simulation_panel', {}));
  assert(!r.ok && (r.error ?? '').includes('unavailable'), 'export unavailable on bare host');

  assert(describeUiAction('import_simulation_panel', { panelJson: 'SECRET' })?.summary === 'import panel', 'describe import');
  assert(describeUiAction('import_simulation_panel', { panelJson: 'SECRET', replacePanelId: 'x' })?.summary === 'update panel', 'describe update');
  const d = describeUiAction('export_simulation_panel', {});
  assert(d !== null && d.summary === 'export panel' && d.label === 'MCP → Simulation', 'describe export');
  assert(!JSON.stringify(describeUiAction('import_simulation_panel', { panelJson: 'SECRET' })).includes('SECRET'), 'no panelJson in log text');
}

void main();
