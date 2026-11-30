import { t } from '../i18n';
import { Channel, invoke } from '@tauri-apps/api/core';
import type { UiRequestDto, UiStateSnapshot } from '../types/mcp';
import type { DatabaseSchemaDto, MessageSchemaDto, SignalSchemaDto } from '../types/netdb';
import { databaseStore, makeCatalogDbId } from '../store/databaseStore';
import type { ExplorerSubTab, ProjectDatabaseEntry } from '../store/databaseStore';
import { bindingSignalKey, runPanelImport } from './simulationPanelImport';
import { diagNavStore, type DiagSubTab } from '../store/diagNavStore';
import { plotStore } from '../store/plotStore';
import { traceSessionsStore } from '../store/traceSessionsStore';
import { traceIdFilterStore } from '../store/traceIdFilterStore';
import { mcpStore } from '../store/mcpStore';
import { mcpUiOverlayStore } from '../store/mcpUiOverlayStore';
import { projectStore } from '../store/projectStore';
import { connectionStore } from '../store/connectionStore';
import { simulationPanelStore } from '../store/simulationPanelStore';
import { workbenchStore } from '../store/workbenchStore';
import { MAX_DB_FILES, MAX_PANELS } from '../utils/projectSanitize';
import { buildLocalCatalogEntries } from '../components/simulation/desktopDbEntries';
import { createClientUid, planDraftPanelFromSelectedDatabases } from '../components/simulation/virtualCanPacking';
import type { SimulationPanelDto } from '../types/simulation';
import { apiParseDatabaseSchema, isTauri } from './ipcClient';
import {
  describeUiAction,
  formatTraceId,
  handleUiRequest,
  type UiHost,
  type UiResponse,
} from './mcpUiHandlers';

let creatingSimulationPanel = false;

function arbKey(arbId: number, isExtended: boolean): string {
  return `${isExtended ? 'EXT' : 'STD'}:${arbId >>> 0}`;
}

interface FoundMessage {
  msg: MessageSchemaDto;
  dbId: string | null;
  busId: number | null;
}

function findMessage(arbId: number, isExtended: boolean | null, busId: number | null): FoundMessage | null {
  const st = databaseStore.getState();
  const variants: boolean[] = isExtended === null ? [false, true] : [isExtended];
  for (const ext of variants) {
    const key = arbKey(arbId, ext);
    if (busId !== null) {
      const lookup = st.busSchemas.get(busId);
      const msg = lookup?.messagesByArbKey.get(key);
      if (lookup && msg) {
        const db = st.databases.find((d) => d.schema === lookup.schema);
        return { msg, dbId: db?.id ?? null, busId };
      }
      continue;
    }
    const inspected = st.messagesByArbKey.get(key);
    if (inspected) return { msg: inspected, dbId: st.inspectedDatabaseId, busId: null };
    for (const [bId, lookup] of st.busSchemas) {
      const msg = lookup.messagesByArbKey.get(key);
      if (msg) {
        const db = st.databases.find((d) => d.schema === lookup.schema);
        return { msg, dbId: db?.id ?? null, busId: bId };
      }
    }
  }
  return null;
}

interface FoundSignal {
  busId: number;
  sig: SignalSchemaDto;
}

function findSignalByName(name: string): FoundSignal | null {
  const want = name.trim().toLowerCase();
  const st = databaseStore.getState();
  for (const [busId, lookup] of st.busSchemas) {
    const sig = lookup.schema.signals.find((s) => s.name.toLowerCase() === want);
    if (sig) return { busId, sig };
  }
  if (st.busSchemas.size === 0 && st.schema) {
    const sig = st.schema.signals.find((s) => s.name.toLowerCase() === want);
    if (sig) return { busId: plotStore.getState().pickerBusId, sig };
  }
  return null;
}

function plottedNames(): string[] {
  return plotStore.getState().series.map((s) => s.signalName);
}

function schemaSignalKeys(schema: DatabaseSchemaDto): Set<string> {
  return new Set(schema.signals.map((s) => bindingSignalKey({ messageKey: s.messageKey, signalName: s.name })));
}

interface PreparedCatalogDbc {
  id: string;
  entry: ProjectDatabaseEntry;
  schema: DatabaseSchemaDto;
  /** Adds the entry to the catalog unless it is already there with a parsed schema. */
  commit(): void;
}

/** Validates + parses a DBC for the workspace catalog without mutating any store. Caller holds the import lock. */
async function prepareCatalogDbc(fileName: string, contentBase64: string): Promise<PreparedCatalogDbc> {
  const { projectId, hasActiveWorkspace } = projectStore.getState();
  let bytes: string;
  try {
    bytes = atob(contentBase64);
  } catch {
    throw new Error('The DBC content is not valid base64');
  }
  if (!bytes.length) throw new Error('The DBC is empty');
  const encodedBytes = btoa(bytes);
  const sizeBytes = bytes.length;
  const id = makeCatalogDbId(fileName);
  const catalogEntry = () => databaseStore.getState().databases.find((entry) => entry.id === id);
  const initialEntry = catalogEntry();
  if (initialEntry && initialEntry.contentBase64 !== encodedBytes) {
    throw new Error('A different DBC already uses this name. Provide a unique file name.');
  }
  const schema = initialEntry?.schema ?? await apiParseDatabaseSchema(fileName, encodedBytes);
  const workspace = projectStore.getState();
  if (workspace.projectId !== projectId || workspace.hasActiveWorkspace !== hasActiveWorkspace) {
    throw new Error('The workspace changed while parsing the DBC');
  }
  const existing = catalogEntry();
  if (existing && existing.contentBase64 !== encodedBytes) {
    throw new Error('A different DBC already uses this name. Provide a unique file name.');
  }
  if (!existing && databaseStore.getState().databases.length >= MAX_DB_FILES) {
    throw new Error('The workspace database catalog is full');
  }
  const entry: ProjectDatabaseEntry = existing ? { ...existing, schema } : {
    id,
    name: fileName.slice(0, -4),
    fileName,
    format: 'dbc',
    contentBase64: encodedBytes,
    sizeBytes,
    uploadedAt: new Date().toISOString(),
    schema,
  };
  return {
    id,
    entry,
    schema,
    commit() {
      if (!existing?.schema) databaseStore.upsertDatabaseEntry(entry);
    },
  };
}

export const realUiHost: UiHost = {
  getState(): UiStateSnapshot {
    const st = databaseStore.getState();
    const view = st.activeDocTab;
    const subTab = view === 'diagnostics' ? diagNavStore.getActiveSubTab() : view === 'symbols' ? st.explorerSubTab : null;
    let selectedMessage: UiStateSnapshot['selectedMessage'] = null;
    if (st.selectedMessageKey !== null) {
      const key = st.selectedMessageKey;
      let msg = st.messagesByKey.get(key);
      let busId: number | null = null;
      // Prefer the bus recorded at selection time, if its schema still holds this message.
      if (st.selectedMessageBusId !== null) {
        const m = st.busSchemas.get(st.selectedMessageBusId)?.messagesByKey.get(key);
        if (m) {
          busId = st.selectedMessageBusId;
          msg = m;
        }
      }
      if (busId === null) {
        const hits: number[] = [];
        for (const [id, l] of st.busSchemas) {
          if (l.messagesByKey.has(key)) hits.push(id);
        }
        // Unambiguous only: exactly one bus schema carries this message.
        if (hits.length === 1) busId = hits[0];
        if (!msg && hits.length > 0) msg = st.busSchemas.get(hits[0])?.messagesByKey.get(key);
      }
      selectedMessage = msg
        ? {
            busId,
            arbId: formatTraceId({ arbId: msg.arbId, isExtended: msg.isExtended }),
            name: msg.name,
          }
        : { busId, arbId: key, name: null };
    }
    const sessionId = traceSessionsStore.getState().activeSessionId;
    const ids = traceIdFilterStore.get(sessionId);
    return {
      activeView: view,
      subTab,
      selectedMessage,
      plotSignals: plottedNames(),
      traceFilterIds: ids === null ? null : ids.map(formatTraceId),
      activeTraceSession: sessionId,
      theme: st.theme,
    };
  },

  navigate(view, subTab): void {
    databaseStore.setActiveDocTab(view);
    if (view === 'diagnostics' && subTab !== null) {
      diagNavStore.setActiveSubTab(subTab as DiagSubTab);
    } else if (view === 'symbols' && subTab !== null) {
      databaseStore.setExplorerSubTab(subTab as ExplorerSubTab);
    }
  },

  selectMessage(arbId, isExtended, busId) {
    const found = findMessage(arbId, isExtended, busId);
    if (!found) return { found: false, name: null };
    databaseStore.selectMessageInSymbolsTab(found.msg.messageKey, found.dbId ?? undefined, found.busId);
    databaseStore.setExplorerSubTab('messages');
    return { found: true, name: found.msg.name };
  },

  setTraceFilter(ids) {
    const sessionId = traceSessionsStore.getState().activeSessionId;
    traceIdFilterStore.set(sessionId, ids);
    return ids === null ? null : ids.map(formatTraceId);
  },

  plotSignals(add, remove, clear) {
    const unknown: string[] = [];
    if (clear) plotStore.clearAllSeries();
    for (const name of remove) {
      const want = name.trim().toLowerCase();
      const hits = plotStore.getState().series.filter((s) => s.signalName.toLowerCase() === want);
      if (hits.length === 0) unknown.push(name);
      for (const h of hits) plotStore.removeSeries(h.key);
    }
    for (const name of add) {
      const f = findSignalByName(name);
      if (!f) unknown.push(name);
      else plotStore.addSignal(f.busId, f.sig);
    }
    databaseStore.setActiveDocTab('plotter');
    return { plotSignals: plottedNames(), unknown };
  },

  async createSimulationPanel(fileName, contentBase64) {
    if (creatingSimulationPanel) throw new Error('A Simulation panel import is already in progress');
    creatingSimulationPanel = true;
    try {
      const prepared = await prepareCatalogDbc(fileName, contentBase64);
      const { entry, id } = prepared;
      if (simulationPanelStore.getState().panels.length >= MAX_PANELS) {
        throw new Error('The workspace Simulation panel list is full');
      }

      const now = new Date().toISOString();
      const catalog = buildLocalCatalogEntries([entry], connectionStore.getState().profiles);
      const draft = planDraftPanelFromSelectedDatabases(catalog, new Set([id]));
      if (draft.widgets.length === 0) {
        throw new Error('The DBC has no usable signals for a Simulation panel');
      }
      const panel: SimulationPanelDto = {
        id: createClientUid('pan'),
        name: `${entry.name} Instruments`,
        description: entry.fileName,
        gridCols: 24,
        rowHeightPx: 42,
        targetDatabaseId: id,
        widgets: draft.widgets,
        generators: draft.generators,
        createdAt: now,
        updatedAt: now,
      };
      prepared.commit();
      simulationPanelStore.upsertPanelFromCloud(panel);
      projectStore.scheduleAutoSave();
      workbenchStore.setSelection({ kind: 'panel', panelId: panel.id });
      databaseStore.setActiveDocTab('panels');
      return { panelId: panel.id, name: panel.name, widgetCount: panel.widgets.length };
    } finally {
      creatingSimulationPanel = false;
    }
  },

  importSimulationPanel(args) {
    return runPanelImport({
      lock: {
        tryAcquire() {
          if (creatingSimulationPanel) return false;
          creatingSimulationPanel = true;
          return true;
        },
        release() {
          creatingSimulationPanel = false;
        },
      },
      maxPanels: MAX_PANELS,
      getPanel: (id) => simulationPanelStore.getState().panels.find((p) => p.id === id),
      panelCount: () => simulationPanelStore.getState().panels.length,
      async prepareDbc(dbc) {
        const p = await prepareCatalogDbc(dbc.fileName, dbc.contentBase64);
        const signalKeys = schemaSignalKeys(p.schema);
        return { databaseId: p.id, signalKeys, commit: p.commit };
      },
      databaseExists: (id) => databaseStore.getState().databases.some((d) => d.id === id),
      signalKeys(databaseId) {
        const schema = databaseStore.getState().databases.find((d) => d.id === databaseId)?.schema;
        return schema ? schemaSignalKeys(schema) : null;
      },
      commitPanel(panel) {
        simulationPanelStore.upsertPanelFromCloud(panel);
        projectStore.scheduleAutoSave();
        workbenchStore.setSelection({ kind: 'panel', panelId: panel.id });
        databaseStore.setActiveDocTab('panels');
      },
      warn: (text) => mcpUiOverlayStore.pushToast('warn', text),
      newId: createClientUid,
      now: () => new Date().toISOString(),
    }, args);
  },

  exportSimulationPanel(panelId) {
    const st = simulationPanelStore.getState();
    const id = panelId ?? st.activePanelId;
    if (id === null) throw new Error('There is no Simulation panel to export');
    if (!st.panels.some((p) => p.id === id)) throw new Error('Simulation panel not found');
    return simulationPanelStore.exportPanelFile(id);
  },

  notify(level, text): void {
    mcpUiOverlayStore.pushToast(level, text);
  },

  confirmBusArm(busId, device, channel) {
    return mcpUiOverlayStore.askConfirm(
      t('onb.mcp.arm.title'),
      t('onb.mcp.arm.message', { bus: busId + 1, device, channel }),
      t('onb.mcp.arm.confirm'),
      60_000,
    );
  },

  confirm(title, message, confirmLabel) {
    return mcpUiOverlayStore.askConfirm(title, message, confirmLabel);
  },
};

async function respond(res: UiResponse): Promise<void> {
  try {
    await invoke('cmd_mcp_ui_respond', {
      requestId: res.requestId,
      ok: res.ok,
      result: res.result,
      error: res.error,
    });
  } catch (err) {
    console.warn('[mcpUiBridge] respond failed:', err);
  }
}

export async function dispatchUiRequest(req: UiRequestDto): Promise<void> {
  const res = await handleUiRequest(realUiHost, req);
  const d = describeUiAction(req.kind, req.args);
  if (d) {
    const entry: Parameters<typeof mcpStore.recordUiAction>[0] = {
      kind: req.kind,
      summary: res.ok ? d.summary : `${d.summary} (${res.error ?? 'failed'})`,
      label: d.label,
      ok: res.ok,
    };
    mcpStore.recordUiAction(entry);
  }
  await respond(res);
}


let attached = false;

/** Attaches the UI request channel once (Tauri desktop only; no-op in browser mode). */
export async function attachMcpUiBridge(): Promise<void> {
  if (!isTauri || attached) return;
  attached = true;
  const channel = new Channel<UiRequestDto>();
  channel.onmessage = (req) => {
    void dispatchUiRequest(req);
  };
  try {
    await invoke('cmd_mcp_ui_attach', { onRequest: channel });
  } catch (err) {
    attached = false;
    console.warn('[mcpUiBridge] attach failed:', err);
  }
}
