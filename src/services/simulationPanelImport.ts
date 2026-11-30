import type {
  SimulationAccentColor,
  SimulationGeneratorSpecDto,
  SimulationPanelDto,
  SimulationSignalBindingDto,
  SimulationValueScaleDto,
  SimulationWaveformKind,
  SimulationWidgetConfigDto,
  SimulationWidgetDto,
  SimulationWidgetKind,
} from '../types/simulation';

/** Pure `.nexuspanel.json` parsing, sanitization and import orchestration. No React / Tauri / store imports. */

export const WIDGET_KINDS: readonly SimulationWidgetKind[] = [
  'gauge', 'bar', 'numeric', 'led', 'enum_badge', 'gear', 'graph', 'map',
  'button', 'checkbox', 'combobox', 'slider', 'knob', 'textbox', 'group',
];
export const ACCENT_COLORS: readonly SimulationAccentColor[] = ['steel', 'cyan', 'emerald', 'amber', 'red', 'blue'];
export const WAVEFORMS: readonly SimulationWaveformKind[] = ['constant', 'sine', 'triangle', 'sawtooth', 'square'];

export const MAX_IMPORT_WIDGETS = 512;
export const MAX_IMPORT_GENERATORS = 256;
const MAX_EXTRA_BINDINGS = 32;
const MAX_OPTIONS = 64;
const MAX_ENUM_ENTRIES = 256;
const MIN_ROW_HEIGHT_PX = 24;
const MAX_ROW_HEIGHT_PX = 96;
const DEFAULT_ROW_HEIGHT_PX = 42;
const GRID_COLS = 24;

type Obj = Record<string, unknown>;

function isObj(v: unknown): v is Obj {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}
function isFiniteNum(v: unknown): v is number {
  return typeof v === 'number' && Number.isFinite(v);
}
function str(v: unknown, max: number, fallback = ''): string {
  return typeof v === 'string' ? v.slice(0, max) : fallback;
}
function pick<T extends string>(list: readonly T[], v: unknown): T | undefined {
  return typeof v === 'string' && (list as readonly string[]).includes(v) ? (v as T) : undefined;
}

class Counter {
  clamped = 0;
  int(v: unknown, min: number, max: number, fallback: number): number {
    if (!isFiniteNum(v)) {
      this.clamped += 1;
      return fallback;
    }
    const r = Math.min(max, Math.max(min, Math.round(v)));
    if (r !== v) this.clamped += 1;
    return r;
  }
}

/** Accepts a v1 file envelope or a bare panel; returns the raw panel object. */
export function parsePanelJson(text: string): Obj {
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    throw new Error('panelJson is not valid JSON');
  }
  if (!isObj(parsed)) throw new Error('panelJson must be a JSON object');
  if ('schemaVersion' in parsed) {
    if (parsed.schemaVersion !== 1) throw new Error('Unsupported schemaVersion (expected 1)');
    if (!isObj(parsed.panel)) throw new Error("panelJson envelope has no 'panel' object");
    return parsed.panel;
  }
  if (Array.isArray(parsed.widgets)) return parsed;
  throw new Error('panelJson is neither a .nexuspanel.json (schemaVersion 1) nor a panel object');
}

function sanitizeBinding(raw: unknown, c: Counter, where: string): SimulationSignalBindingDto {
  if (!isObj(raw) || typeof raw.messageKey !== 'string' || typeof raw.signalName !== 'string'
    || raw.messageKey.length === 0 || raw.signalName.length === 0) {
    throw new Error(`${where}: invalid signal binding`);
  }
  const out: SimulationSignalBindingDto = {
    busId: c.int(raw.busId ?? 0, 0, 255, 0),
    messageKey: raw.messageKey.slice(0, 64),
    messageName: str(raw.messageName, 128),
    arbId: c.int(raw.arbId ?? 0, 0, 0x1fffffff, 0),
    isExtended: raw.isExtended === true,
    signalName: raw.signalName.slice(0, 128),
    unit: str(raw.unit, 32),
    min: isFiniteNum(raw.min) ? raw.min : 0,
    max: isFiniteNum(raw.max) ? raw.max : 100,
    factor: isFiniteNum(raw.factor) ? raw.factor : 1,
    offset: isFiniteNum(raw.offset) ? raw.offset : 0,
    decimals: c.int(raw.decimals ?? 0, 0, 10, 0),
    color: str(raw.color, 32, ''),
  };
  if (typeof raw.databaseId === 'string') out.databaseId = raw.databaseId.slice(0, 160);
  if (typeof raw.databaseName === 'string') out.databaseName = raw.databaseName.slice(0, 128);
  return out;
}

function sanitizeScale(raw: unknown): SimulationValueScaleDto | undefined {
  if (!isObj(raw)) return undefined;
  const out: SimulationValueScaleDto = {};
  for (const k of ['min', 'max'] as const) if (isFiniteNum(raw[k])) out[k] = raw[k];
  for (const k of ['warnLow', 'warnHigh', 'critLow', 'critHigh'] as const) {
    const v = raw[k];
    if (v === null) out[k] = null;
    else if (isFiniteNum(v)) out[k] = v;
  }
  return out;
}

function sanitizeOptions(raw: unknown): { label: string; value: number }[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out: { label: string; value: number }[] = [];
  for (const o of raw.slice(0, MAX_OPTIONS)) {
    if (isObj(o) && isFiniteNum(o.value)) out.push({ label: str(o.label, 64), value: o.value });
  }
  return out;
}

const NUM_KEYS = [
  'min', 'max', 'step', 'majorTicks', 'gaugeObdPid', 'ledThreshold', 'timeWindowSec', 'mapZoom',
  'mapCenterLat', 'mapCenterLon', 'mapTrailMaxPoints', 'pressValue', 'releaseValue', 'pulseDurationMs',
  'stepDelta', 'checkedValue', 'uncheckedValue', 'txCycleMs', 'maxLength', 'fixedLength', 'padByte',
  'textByteOffset', 'textByteLength', 'textByteLen',
] as const;
const NULLABLE_NUM_KEYS = ['warnLow', 'warnHigh', 'critLow', 'critHigh'] as const;
const BOOL_KEYS = [
  'showNeedle', 'showDigital', 'showPeakHold', 'showRawHex', 'autoScaleY', 'showLegend', 'mapAutoFollow',
  'mapShowTrail', 'mapClickToSimulate', 'stepWrap', 'requireConfirm', 'showNumericInput', 'sendOnEnter',
  'confirmBeforeSend',
] as const;
const STR_KEYS = [
  'onLabel', 'offLabel', 'buttonLabel', 'hotkey', 'confirmPrompt', 'checkLabel', 'placeholder', 'subtitle',
] as const;
const ENUM_KEYS: readonly [keyof SimulationWidgetConfigDto, readonly string[]][] = [
  ['gaugeAppearance', ['cockpit', 'semicircle', 'hud']],
  ['orientation', ['horizontal', 'vertical']],
  ['fontSize', ['sm', 'md', 'lg']],
  ['ledOperator', ['eq', 'neq', 'gt', 'gte', 'lt', 'lte']],
  ['mapTileStyle', ['osm_standard', 'osm_dark', 'osm_hot', 'custom']],
  ['buttonMode', ['momentary', 'toggle', 'pulse', 'step', 'cycle']],
  ['textMode', ['display', 'input', 'readwrite']],
  ['textFormat', ['decimal', 'hex', 'ascii', 'enum']],
];

function sanitizeConfig(raw: unknown, c: Counter, where: string): SimulationWidgetConfigDto {
  const cfg: SimulationWidgetConfigDto = {};
  if (!isObj(raw)) return cfg;
  const w = cfg as Record<string, unknown>;
  for (const k of NUM_KEYS) if (isFiniteNum(raw[k])) w[k] = raw[k];
  for (const k of NULLABLE_NUM_KEYS) {
    if (raw[k] === null) w[k] = null;
    else if (isFiniteNum(raw[k])) w[k] = raw[k];
  }
  for (const k of BOOL_KEYS) if (typeof raw[k] === 'boolean') w[k] = raw[k];
  for (const k of STR_KEYS) if (typeof raw[k] === 'string') w[k] = (raw[k] as string).slice(0, 256);
  for (const [k, list] of ENUM_KEYS) {
    const v = pick(list, raw[k]);
    if (v !== undefined) w[k] = v;
  }
  if (typeof raw.mapCustomTileUrl === 'string' && /^https?:\/\//i.test(raw.mapCustomTileUrl)) {
    cfg.mapCustomTileUrl = raw.mapCustomTileUrl.slice(0, 512);
  }
  const scale = sanitizeScale(raw.gaugeObdScale);
  if (scale) cfg.gaugeObdScale = scale;
  if (isObj(raw.enumMap)) {
    const map: Record<string, string> = {};
    for (const [k, v] of Object.entries(raw.enumMap).slice(0, MAX_ENUM_ENTRIES)) {
      if (typeof v === 'string') map[k.slice(0, 32)] = v.slice(0, 64);
    }
    cfg.enumMap = map;
  }
  const cycle = sanitizeOptions(raw.cycleOptions);
  if (cycle) cfg.cycleOptions = cycle;
  const options = sanitizeOptions(raw.options);
  if (options) cfg.options = options;
  if (Array.isArray(raw.extraBindings)) {
    cfg.extraBindings = raw.extraBindings
      .slice(0, MAX_EXTRA_BINDINGS)
      .map((b) => sanitizeBinding(b, c, `${where} extraBindings`));
  }
  for (const k of ['lonBinding', 'headingBinding', 'speedBinding'] as const) {
    if (raw[k] === null) cfg[k] = null;
    else if (raw[k] !== undefined) cfg[k] = sanitizeBinding(raw[k], c, `${where} ${k}`);
  }
  return cfg;
}

function sanitizeWidget(raw: unknown, index: number, c: Counter, genId: (p: string) => string): SimulationWidgetDto {
  const where = `widget #${index + 1}`;
  if (!isObj(raw)) throw new Error(`${where}: must be an object`);
  const kind = pick(WIDGET_KINDS, raw.kind);
  if (!kind) throw new Error(`${where}: unsupported kind`);
  const lay = isObj(raw.layout) ? raw.layout : {};
  const col = c.int(lay.col ?? 0, 0, GRID_COLS - 1, 0);
  const row = c.int(lay.row ?? 0, 0, 399, 0);
  const h = c.int(lay.h ?? 4, 1, 48, 4);
  const wRaw = c.int(lay.w ?? 4, 1, GRID_COLS, 4);
  const wFit = Math.min(wRaw, GRID_COLS - col);
  if (wFit !== wRaw) c.clamped += 1;
  return {
    id: genId('wgt'),
    kind,
    title: str(raw.title, 128),
    accentColor: pick(ACCENT_COLORS, raw.accentColor) ?? 'steel',
    layout: { col, row, w: wFit, h },
    binding: raw.binding === null || raw.binding === undefined ? null : sanitizeBinding(raw.binding, c, where),
    config: sanitizeConfig(raw.config, c, where),
  };
}

function sanitizeGenerator(raw: unknown, index: number, c: Counter, genId: (p: string) => string): SimulationGeneratorSpecDto {
  const where = `generator #${index + 1}`;
  if (!isObj(raw)) throw new Error(`${where}: must be an object`);
  const waveform = pick(WAVEFORMS, raw.waveform);
  if (!waveform) throw new Error(`${where}: unsupported waveform`);
  return {
    id: genId('gen'),
    // Safety invariant: an import never starts signal generation / TX.
    enabled: false,
    binding: sanitizeBinding(raw.binding, c, where),
    waveform,
    min: isFiniteNum(raw.min) ? raw.min : 0,
    max: isFiniteNum(raw.max) ? raw.max : 100,
    constantValue: isFiniteNum(raw.constantValue) ? raw.constantValue : 0,
    frequencyHz: isFiniteNum(raw.frequencyHz) ? raw.frequencyHz : 1,
  };
}

export interface SanitizedPanelBody {
  name: string;
  description: string;
  gridCols: number;
  rowHeightPx: number;
  targetDatabaseId: string | null;
  widgets: SimulationWidgetDto[];
  generators: SimulationGeneratorSpecDto[];
  clamped: number;
}

export function sanitizeImportedPanel(raw: Obj, genId: (prefix: string) => string): SanitizedPanelBody {
  const widgetsRaw = Array.isArray(raw.widgets) ? raw.widgets : [];
  const generatorsRaw = Array.isArray(raw.generators) ? raw.generators : [];
  if (widgetsRaw.length > MAX_IMPORT_WIDGETS) throw new Error(`The panel has more than ${MAX_IMPORT_WIDGETS} widgets`);
  if (generatorsRaw.length > MAX_IMPORT_GENERATORS) throw new Error(`The panel has more than ${MAX_IMPORT_GENERATORS} generators`);
  const c = new Counter();
  const widgets = widgetsRaw.map((w, i) => sanitizeWidget(w, i, c, genId));
  const generators = generatorsRaw.map((g, i) => sanitizeGenerator(g, i, c, genId));
  const rowHeight = isFiniteNum(raw.rowHeightPx)
    ? Math.min(MAX_ROW_HEIGHT_PX, Math.max(MIN_ROW_HEIGHT_PX, Math.round(raw.rowHeightPx)))
    : DEFAULT_ROW_HEIGHT_PX;
  return {
    name: str(raw.name, 128).trim() || 'Imported Panel',
    description: str(raw.description, 1024),
    gridCols: GRID_COLS,
    rowHeightPx: rowHeight,
    targetDatabaseId: typeof raw.targetDatabaseId === 'string' && raw.targetDatabaseId ? raw.targetDatabaseId.slice(0, 160) : null,
    widgets,
    generators,
    clamped: c.clamped,
  };
}

export function bindingSignalKey(b: { messageKey: string; signalName: string }): string {
  return `${b.messageKey}::${b.signalName}`;
}

/** `resolve(databaseId)` returns the `messageKey::signalName` set of that database, or null if unknown. */
export function findUnresolvedBindings(
  body: Pick<SanitizedPanelBody, 'widgets' | 'generators' | 'targetDatabaseId'>,
  resolve: (databaseId: string) => ReadonlySet<string> | null,
): string[] {
  const out = new Set<string>();
  const check = (label: string, b: SimulationSignalBindingDto): void => {
    const ids = [b.databaseId, body.targetDatabaseId].filter((x): x is string => typeof x === 'string');
    const key = bindingSignalKey(b);
    if (!ids.some((id) => resolve(id)?.has(key) === true)) out.add(`${label}: ${key}`);
  };
  for (const w of body.widgets) {
    const label = w.title || w.kind;
    if (w.binding) check(label, w.binding);
    for (const b of w.config.extraBindings ?? []) check(label, b);
    for (const b of [w.config.lonBinding, w.config.headingBinding, w.config.speedBinding]) if (b) check(label, b);
  }
  for (const g of body.generators) check('generator', g.binding);
  return [...out];
}

export interface PanelImportArgs {
  panelJson: string;
  replacePanelId: string | null;
  dbc: { fileName: string; contentBase64: string } | null;
}

export interface PanelImportResult {
  panelId: string;
  name: string;
  widgetCount: number;
  replaced: boolean;
  unresolvedBindings: string[];
  clamped: number;
}

export interface PreparedDbc {
  databaseId: string;
  signalKeys: ReadonlySet<string>;
  /** Adds the DBC to the catalog (synchronous, called only when the whole import is accepted). */
  commit(): void;
}

export interface PanelImportDeps {
  lock: { tryAcquire(): boolean; release(): void };
  maxPanels: number;
  getPanel(id: string): SimulationPanelDto | undefined;
  panelCount(): number;
  prepareDbc(dbc: { fileName: string; contentBase64: string }): Promise<PreparedDbc>;
  databaseExists(id: string): boolean;
  signalKeys(databaseId: string): ReadonlySet<string> | null;
  commitPanel(panel: SimulationPanelDto, replaced: boolean): void;
  warn(text: string): void;
  newId(prefix: string): string;
  now(): string;
}

export async function runPanelImport(deps: PanelImportDeps, args: PanelImportArgs): Promise<PanelImportResult> {
  if (!deps.lock.tryAcquire()) throw new Error('A Simulation panel import is already in progress');
  try {
    const body = sanitizeImportedPanel(parsePanelJson(args.panelJson), deps.newId);
    const existing = args.replacePanelId !== null ? deps.getPanel(args.replacePanelId) : undefined;
    if (args.replacePanelId !== null && !existing) {
      throw new Error('The panel to replace was not found');
    }
    if (!existing && deps.panelCount() >= deps.maxPanels) {
      throw new Error('The workspace Simulation panel list is full');
    }

    const prepared = args.dbc ? await deps.prepareDbc(args.dbc) : null;
    const targetDatabaseId = prepared ? prepared.databaseId : body.targetDatabaseId;
    const resolved = { ...body, targetDatabaseId };
    const unresolvedBindings = findUnresolvedBindings(resolved, (id) =>
      prepared && id === prepared.databaseId ? prepared.signalKeys : deps.signalKeys(id));
    if (!prepared && (targetDatabaseId === null || !deps.databaseExists(targetDatabaseId))) {
      deps.warn('Panel target database is not in the catalog; bindings stay unresolved');
    }

    const now = deps.now();
    const panel: SimulationPanelDto = {
      ...(existing?.projectId !== undefined ? { projectId: existing.projectId } : {}),
      id: existing ? existing.id : deps.newId('pan'),
      name: body.name,
      description: body.description,
      gridCols: body.gridCols,
      rowHeightPx: body.rowHeightPx,
      targetDatabaseId,
      widgets: body.widgets,
      generators: body.generators,
      createdAt: existing ? existing.createdAt : now,
      updatedAt: now,
    };
    prepared?.commit();
    deps.commitPanel(panel, existing !== undefined);
    return {
      panelId: panel.id,
      name: panel.name,
      widgetCount: panel.widgets.length,
      replaced: existing !== undefined,
      unresolvedBindings,
      clamped: body.clamped,
    };
  } finally {
    deps.lock.release();
  }
}
