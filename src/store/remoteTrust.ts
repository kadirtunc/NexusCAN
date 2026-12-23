import { t } from '../i18n';
import type { StatusBanner } from '../components/TopBar';
import { connectionStore } from './connectionStore';
import { extractAgentFingerprint } from './remoteTokens';

/** For a failed remote_direct connect whose error carries the agent TLS fingerprint, returns a "trust" banner action. */
export function fingerprintTrustAction(
  profileId: string,
  errMessage: string,
): StatusBanner['action'] | undefined {
  const fp = extractAgentFingerprint(errMessage);
  const prof = connectionStore.getState().profiles.find((p) => p.id === profileId);
  if (!fp || !prof || prof.driverFamily !== 'remote_direct') return undefined;
  return {
    label: t('conn.remote.trustFp'),
    onClick: () => connectionStore.upsertProfile({ ...prof, remoteTlsFingerprint: fp }),
  };
}
