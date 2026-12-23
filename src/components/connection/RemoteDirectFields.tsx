import React from 'react';
import { useI18n } from '../../i18n';
import type { SavedConnectionProfile } from '../../store/connectionStore';
import type { RemoteCloudSelection } from './RemoteCloudFields';

export interface RemoteDirectConfig {
  /** "host[:port]" without scheme. */
  host: string;
  tls: boolean;
  token: string;
  fingerprint: string;
}

/** Profile `remoteHost` value: bare host means wss (contract §3.2), `ws://` prefix means plaintext. */
export function remoteDirectHostForProfile(cfg: RemoteDirectConfig): string {
  const h = cfg.host.trim();
  return cfg.tls ? h : `ws://${h}`;
}

/** Inverse of `remoteDirectHostForProfile`; the token is a secret and comes from the token store. */
export function remoteDirectFromProfile(
  p: Pick<SavedConnectionProfile, 'remoteHost' | 'remoteTlsFingerprint'>,
  token: string,
): RemoteDirectConfig {
  const raw = p.remoteHost ?? '';
  const tls = !raw.startsWith('ws://');
  return {
    host: tls ? raw : raw.slice('ws://'.length),
    tls,
    token,
    fingerprint: p.remoteTlsFingerprint ?? '',
  };
}

/** Remote-only profile fields shared by the top-bar modal and the Connections editor. Never contains the token. */
export function remoteProfileFields(
  family: string,
  direct: RemoteDirectConfig,
  cloud: RemoteCloudSelection,
): Pick<
  SavedConnectionProfile,
  'remoteHost' | 'remoteTlsFingerprint' | 'cloudStreamId' | 'cloudDeviceName'
> {
  const isDirect = family === 'remote_direct';
  const isCloud = family === 'remote_cloud';
  return {
    remoteHost: isDirect ? remoteDirectHostForProfile(direct) : null,
    remoteTlsFingerprint: isDirect && direct.tls ? direct.fingerprint.trim() || null : null,
    cloudStreamId: isCloud ? cloud.streamId : null,
    cloudDeviceName: isCloud ? cloud.deviceName : null,
  };
}

/** Remote profiles are listen-only for direct=false / cloud=true exactly as the modal persists them. */
export function remoteListenOnly(family: string): boolean {
  return family === 'remote_cloud';
}

export function isRemoteIncomplete(
  family: string,
  direct: RemoteDirectConfig,
  cloud: RemoteCloudSelection,
): boolean {
  return (
    (family === 'remote_direct' && direct.host.trim().length === 0) ||
    (family === 'remote_cloud' && !cloud.streamId)
  );
}

interface Props {
  value: RemoteDirectConfig;
  onChange: (next: RemoteDirectConfig) => void;
}

const inputStyle: React.CSSProperties = {
  backgroundColor: 'var(--bg-input)',
  borderColor: 'var(--border-strong)',
  color: 'var(--text-primary)',
};
const labelCls = 'block text-[11px] text-[var(--text-secondary)] mb-1';
const inputCls = 'w-full h-[26px] px-2 border text-[11px] font-mono tabular-nums focus:outline-none';

export const RemoteDirectFields: React.FC<Props> = ({ value, onChange }) => {
  const { t } = useI18n();
  const set = (patch: Partial<RemoteDirectConfig>): void => onChange({ ...value, ...patch });
  return (
    <div className="grid grid-cols-2 gap-2.5">
      <div className="col-span-2">
        <label className={labelCls}>{t('conn.remote.host')}</label>
        <div className="flex gap-1">
          <select
            aria-label={t('conn.remote.scheme')}
            value={value.tls ? 'wss' : 'ws'}
            onChange={(e) => set({ tls: e.target.value === 'wss' })}
            style={inputStyle}
            className="h-[26px] px-1 border text-[11px] font-mono focus:outline-none"
          >
            <option value="wss">wss://</option>
            <option value="ws">ws://</option>
          </select>
          <input
            type="text"
            value={value.host}
            onChange={(e) => set({ host: e.target.value })}
            placeholder={t('conn.remote.hostPlaceholder')}
            style={inputStyle}
            className={inputCls}
          />
        </div>
        {!value.tls && (
          <div className="mt-1 text-[11px] text-[var(--status-warn)]" role="alert">
            {t('conn.remote.wsWarn')}
          </div>
        )}
      </div>
      <div>
        <label className={labelCls}>{t('conn.remote.token')}</label>
        <input
          type="password"
          autoComplete="off"
          value={value.token}
          onChange={(e) => set({ token: e.target.value })}
          style={inputStyle}
          className={inputCls}
        />
        <div className="mt-1 text-[10px] text-[var(--text-muted)]">{t('conn.remote.tokenHint')}</div>
      </div>
      {value.tls && (
        <div>
          <label className={labelCls}>{t('conn.remote.fingerprint')}</label>
          <input
            type="text"
            value={value.fingerprint}
            onChange={(e) => set({ fingerprint: e.target.value })}
            placeholder="AB:CD:..."
            style={inputStyle}
            className={inputCls}
          />
          <div className="mt-1 text-[10px] text-[var(--text-muted)]">
            {t('conn.remote.fingerprintHint')}
          </div>
        </div>
      )}
    </div>
  );
};
