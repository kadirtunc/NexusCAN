import React, { useCallback, useEffect, useState } from 'react';
import { RefreshCw } from 'lucide-react';
import { useI18n } from '../../i18n';
import { cloudBridgeStore, useCloudBridgeStore } from '../../store/cloudBridgeStore';

export interface LiveRoomSummary {
  streamId: string;
  deviceName: string;
  adapterSummary: string;
  state: string;
  fpsRx: number;
  projectName: string;
}

export interface RemoteCloudSelection {
  streamId: string | null;
  deviceName: string | null;
}

interface Props {
  value: RemoteCloudSelection;
  onChange: (next: RemoteCloudSelection) => void;
}

/** Runtime validation of `GET /api/orgs/<orgId>/live`; malformed rooms are dropped. */
export function parseLiveRooms(body: unknown): LiveRoomSummary[] {
  if (typeof body !== 'object' || body === null) throw new Error('invalid response');
  const rooms = (body as Record<string, unknown>).rooms;
  if (!Array.isArray(rooms)) throw new Error('invalid response');
  const out: LiveRoomSummary[] = [];
  for (const r of rooms as unknown[]) {
    if (typeof r !== 'object' || r === null) continue;
    const o = r as Record<string, unknown>;
    if (typeof o.streamId !== 'string' || o.streamId.length === 0) continue;
    out.push({
      streamId: o.streamId,
      deviceName: typeof o.deviceName === 'string' ? o.deviceName : o.streamId,
      adapterSummary: typeof o.adapterSummary === 'string' ? o.adapterSummary : '',
      state: typeof o.state === 'string' ? o.state : '',
      fpsRx: typeof o.fpsRx === 'number' && Number.isFinite(o.fpsRx) ? o.fpsRx : 0,
      projectName: typeof o.projectName === 'string' ? o.projectName : '',
    });
  }
  return out;
}

const btnStyle: React.CSSProperties = {
  backgroundColor: 'var(--bg-toolbar)',
  borderColor: 'var(--border-strong)',
  color: 'var(--text-primary)',
};

export const RemoteCloudFields: React.FC<Props> = ({ value, onChange }) => {
  const { t } = useI18n();
  const cloud = useCloudBridgeStore();
  const { sessionToken, cloudBaseUrl, selectedOrgId } = cloud;
  const [rooms, setRooms] = useState<LiveRoomSummary[]>([]);
  const [loading, setLoading] = useState<boolean>(false);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async (): Promise<void> => {
    if (!sessionToken || !selectedOrgId) return;
    setLoading(true);
    setError(null);
    try {
      const base = cloudBaseUrl.replace(/\/+$/, '');
      const res = await fetch(`${base}/api/orgs/${encodeURIComponent(selectedOrgId)}/live`, {
        headers: { Authorization: `Bearer ${sessionToken}` },
      });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      setRooms(parseLiveRooms(await res.json()));
    } catch (err) {
      setRooms([]);
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }, [sessionToken, selectedOrgId, cloudBaseUrl]);

  useEffect(() => {
    void load();
  }, [load]);

  if (!sessionToken) {
    return (
      <div className="flex items-center gap-2 text-[11px] text-[var(--status-warn)]" role="alert">
        <span>{t('conn.remote.cloudLoginRequired')}</span>
        <button
          type="button"
          onClick={() => cloudBridgeStore.setModalOpen(true)}
          style={btnStyle}
          className="h-[24px] px-2 border text-[11px] cursor-pointer"
        >
          {t('conn.remote.cloudOpenWorkspace')}
        </button>
      </div>
    );
  }

  return (
    <div>
      <div className="flex items-center justify-between mb-1">
        <span className="text-[11px] text-[var(--text-secondary)]">
          {t('conn.remote.cloudDevices')}
        </span>
        <button
          type="button"
          onClick={() => void load()}
          disabled={loading || !selectedOrgId}
          style={btnStyle}
          className="h-[22px] px-2 border text-[11px] cursor-pointer inline-flex items-center gap-1 disabled:opacity-50"
        >
          <RefreshCw className="w-3 h-3" />
          {t('conn.remote.cloudRefresh')}
        </button>
      </div>
      {!selectedOrgId && (
        <div className="text-[11px] text-[var(--status-warn)]">{t('conn.remote.cloudNoOrg')}</div>
      )}
      {loading && (
        <div className="text-[11px] text-[var(--text-muted)]">{t('conn.remote.cloudLoading')}</div>
      )}
      {error && (
        <div className="text-[11px] text-[var(--status-critical)]" role="alert">
          {t('conn.remote.cloudFailed', { err: error })}
        </div>
      )}
      {!loading && !error && selectedOrgId && rooms.length === 0 && (
        <div className="text-[11px] text-[var(--text-muted)]">{t('conn.remote.cloudEmpty')}</div>
      )}
      <div
        style={{ borderColor: 'var(--border-strong)' }}
        className={`border max-h-[132px] overflow-y-auto ${rooms.length === 0 ? 'hidden' : ''}`}
      >
        {rooms.map((r) => {
          const selected = value.streamId === r.streamId;
          return (
            <button
              key={r.streamId}
              type="button"
              onClick={() => onChange({ streamId: r.streamId, deviceName: r.deviceName })}
              style={{
                backgroundColor: selected ? 'var(--bg-header)' : 'var(--bg-input)',
                color: 'var(--text-primary)',
                borderBottom: '1px solid var(--border-strong)',
              }}
              className="w-full text-left px-2 py-1 text-[11px] cursor-pointer flex items-center gap-2"
            >
              <span className="font-medium truncate">{r.deviceName}</span>
              <span className="text-[var(--text-muted)] truncate">{r.adapterSummary}</span>
              <span className="ml-auto font-mono tabular-nums text-[var(--text-secondary)]">
                {r.state} · {r.fpsRx.toFixed(0)} fps
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
};
