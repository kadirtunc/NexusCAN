/**
 * Secrets for remote_direct / remote_cloud profiles. Kept OUT of SavedConnectionProfile so they can
 * never leak into the persisted profile list or an exported project file (contract remote-device-v1 §4).
 */
const TOKENS_KEY = 'nexuscan.remoteTokens.v1';
const CLOUD_SESSION_KEY = 'nexuscan:cloudBridgeSession:v1';

export const CLOUD_LOGIN_REQUIRED = 'Cloud login required';

function readTokenMap(): Record<string, string> {
  if (typeof window === 'undefined') return {};
  try {
    const parsed: unknown = JSON.parse(window.localStorage.getItem(TOKENS_KEY) ?? '{}');
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) return {};
    const out: Record<string, string> = {};
    for (const [k, v] of Object.entries(parsed)) {
      if (typeof v === 'string') out[k] = v;
    }
    return out;
  } catch {
    return {};
  }
}

export function getRemoteToken(profileId: string): string | null {
  return readTokenMap()[profileId] ?? null;
}

export function setRemoteToken(profileId: string, token: string): void {
  const map = readTokenMap();
  if (token) map[profileId] = token;
  else delete map[profileId];
  try {
    window.localStorage.setItem(TOKENS_KEY, JSON.stringify(map));
  } catch {
    // storage unavailable: token must be re-entered
  }
}

export function deleteRemoteToken(profileId: string): void {
  setRemoteToken(profileId, '');
}

/**
 * Cloud session read straight from cloudBridgeStore's persisted session: importing the store here would
 * create an import cycle (cloudBridgeStore -> connectionStore). Re-read on every connect.
 */
export function readCloudSession(): { baseUrl: string; token: string } | null {
  if (typeof window === 'undefined') return null;
  try {
    const parsed: unknown = JSON.parse(window.localStorage.getItem(CLOUD_SESSION_KEY) ?? 'null');
    if (typeof parsed !== 'object' || parsed === null) return null;
    const r = parsed as Record<string, unknown>;
    if (typeof r.sessionToken !== 'string' || !r.sessionToken) return null;
    if (typeof r.cloudBaseUrl !== 'string' || !r.cloudBaseUrl) return null;
    return { baseUrl: r.cloudBaseUrl, token: r.sessionToken };
  } catch {
    return null;
  }
}

export function isRemoteFamily(family: string | null | undefined): boolean {
  return family === 'remote_direct' || family === 'remote_cloud';
}

const FP_RE = /agent TLS fingerprint is ([0-9A-Fa-f]{2}(?::[0-9A-Fa-f]{2})+)/;

/** Extracts the TLS fingerprint from the backend's first-connect pin hint, or null. */
export function extractAgentFingerprint(message: string): string | null {
  return FP_RE.exec(message)?.[1] ?? null;
}
