import { useSyncExternalStore } from 'react';
import type {
  ChannelConfigDto,
  DetectedChannelDetailDto,
  DriverFamilyStatusDto,
  DriverFamilyId,
  DriverProbeReportDto,
} from '../types/hal';
import { logUiDebugEvent } from './debugConsoleStore';
import {
  CLOUD_LOGIN_REQUIRED,
  deleteRemoteToken,
  getRemoteToken,
  readCloudSession,
} from './remoteTokens';

const STORAGE_KEY = 'nexuscan:connectionProfiles:v2';

export const MAX_BUS_ID = 255;

export function clampBusId(raw: number): number {
  return Math.max(0, Math.min(MAX_BUS_ID, Math.trunc(Number.isFinite(raw) ? raw : 0)));
}

export function findNextFreeBusId(
  profiles: readonly Pick<SavedConnectionProfile, 'busId'>[],
): number {
  const occupied = new Set<number>();
  for (let i = 0; i < profiles.length; i++) {
    occupied.add(clampBusId(profiles[i].busId));
  }
  for (let slot = 0; slot <= MAX_BUS_ID; slot++) {
    if (!occupied.has(slot)) {
      return slot;
    }
  }
  return 0;
}

export interface SavedConnectionProfile {
  id: string;
  name: string;
  busId: number; // 0..7 -> Bus 1..Bus 8
  driverFamily: DriverFamilyId;
  deviceId: string;
  adapterChannel: string;
  serialPort: string;
  serialBaudRate: number;
  serialDtrRts: boolean;
  /** CANsub only (optional, absent on older saved profiles). */
  networkHost?: string | null;
  networkDeviceId?: string | null;
  networkAcceptAnyDevice?: boolean;
  /** remote_direct: "host[:port]" with optional ws:// / wss:// prefix. Token lives in remoteTokens.ts, never here. */
  remoteHost?: string | null;
  remoteTlsFingerprint?: string | null;
  /** remote_cloud: selected live room. */
  cloudStreamId?: string | null;
  cloudDeviceName?: string | null;
  bitrateProfileId: string;
  bitrate: number;
  enableFd: boolean;
  dataBitrate: number;
  listenOnly: boolean;
  /** Fail-closed: backend refuses Listen-Only connects that are software-enforced only. */
  requireHardwareListenOnly?: boolean;
  mockFpsPreset: number | null;
  autoConnectOnProjectLoad: boolean;
  notes: string;
  databaseIds: string[];
}

export interface ConnectionStoreState {
  profiles: readonly SavedConnectionProfile[];
  selectedProfileId: string | null;
  probeReport: DriverProbeReportDto | null;
}

export const SERIAL_BAUD_RATES: readonly number[] = [
  115_200,
  230_400,
  460_800,
  921_600,
  1_000_000,
  2_000_000,
  3_000_000,
];

export const NOMINAL_BITRATES: readonly { value: number; label: string }[] = [
  { value: 10_000, label: '10 kbit/s' },
  { value: 20_000, label: '20 kbit/s' },
  { value: 50_000, label: '50 kbit/s' },
  { value: 100_000, label: '100 kbit/s' },
  { value: 125_000, label: '125 kbit/s (CANopen)' },
  { value: 250_000, label: '250 kbit/s (J1939)' },
  { value: 500_000, label: '500 kbit/s (Automotive Std)' },
  { value: 800_000, label: '800 kbit/s' },
  { value: 1_000_000, label: '1 Mbit/s' },
];

export const DATA_BITRATES_FD: readonly { value: number; label: string }[] = [
  { value: 1_000_000, label: '1 Mbit/s' },
  { value: 2_000_000, label: '2 Mbit/s (Automotive FD)' },
  { value: 4_000_000, label: '4 Mbit/s' },
  { value: 5_000_000, label: '5 Mbit/s' },
  { value: 8_000_000, label: '8 Mbit/s' },
];

/**
 * CANsub (80 MHz clock, one shared BRP 1..32 for nominal and data phase) cannot open every
 * nominal/data pair. Mirrors nexus-hal cansub_drv select_fd_timing bitrate-matrix test; keep in sync.
 * Classic CAN: all nominal rates open. CAN-FD: 10k/20k nominal never open (no FD at all);
 * 50k/100k nominal fail at 4M/5M/8M data; 125k nominal fails at 8M data.
 * Use only when driverFamily === 'cansub'; other families are unaffected.
 */
const CANSUB_FD_UNSUPPORTED: ReadonlySet<string> = new Set<string>([
  ...[10_000, 20_000].flatMap((n) =>
    [1_000_000, 2_000_000, 4_000_000, 5_000_000, 8_000_000].map((d) => `${n}:${d}`),
  ),
  ...[50_000, 100_000].flatMap((n) => [4_000_000, 5_000_000, 8_000_000].map((d) => `${n}:${d}`)),
  '125000:8000000',
]);

/** True when CANsub can open the nominal (and, for FD, data) bitrate combination. */
export function isCansubBitrateSupported(
  nominal: number,
  data: number | null,
  fd: boolean,
): boolean {
  if (!fd) return true;
  if (data === null) return false;
  return !CANSUB_FD_UNSUPPORTED.has(`${nominal}:${data}`);
}

/** CANsub can run CAN-FD at this nominal bitrate with at least one data bitrate. */
export function isCansubFdAvailable(nominal: number): boolean {
  return DATA_BITRATES_FD.some((d) => isCansubBitrateSupported(nominal, d.value, true));
}

/** Nearest supported data bitrate at or below `data` (null when none exists). */
export function nearestCansubDataBitrate(nominal: number, data: number): number | null {
  const below = DATA_BITRATES_FD.map((d) => d.value)
    .filter((v) => v <= data && isCansubBitrateSupported(nominal, v, true))
    .sort((a, b) => b - a);
  return below.length > 0 ? below[0] : null;
}

/** Default PCAN channel text when nothing is detected. Never presented as detected hardware. */
export const PCAN_DEFAULT_CHANNEL = 'PCAN_USBBUS1';

/** Manual-entry hint only (input datalist); NOT a list of detected hardware. */
export const PCAN_MANUAL_ENTRY_HINT: readonly string[] = [
  'PCAN_USBBUS1',
  'PCAN_PCIBUS1',
];

export interface DetectedPcanChannel {
  channelId: string;
  label: string;
  state: string;
  occupied: boolean;
}

/** Unique (by channelId) channels actually reported by the probe for a family. */
export function getDetectedChannels(
  family: DriverFamilyStatusDto | undefined,
): DetectedPcanChannel[] {
  const out = new Map<string, DetectedPcanChannel>();
  const details: readonly DetectedChannelDetailDto[] = family?.channelDetails ?? [];
  for (const cd of details) {
    const id = cd.channelId.trim();
    if (id && !out.has(id)) {
      out.set(id, {
        channelId: id,
        label: cd.label || id,
        state: cd.state,
        occupied: cd.state === 'occupied' || cd.state === 'busy',
      });
    }
  }
  for (const raw of family?.detectedChannels ?? []) {
    const id = raw.trim();
    if (id && !out.has(id)) {
      out.set(id, { channelId: id, label: id, state: 'up', occupied: false });
    }
  }
  return Array.from(out.values());
}

/** Detected PCAN channel ids only; falls back to the single default text (no invented buses). */
export function pcanCandidateChannels(
  family: DriverFamilyStatusDto | undefined,
): string[] {
  const ids = getDetectedChannels(family).map((c) => c.channelId);
  return ids.length > 0 ? ids : [PCAN_DEFAULT_CHANNEL];
}

export const KVASER_ADAPTER_CHANNELS: readonly string[] = [
  '0',
  '1',
  '2',
  '3',
  '4',
  '5',
  '6',
  '7',
];

export const VECTOR_XL_ADAPTER_CHANNELS = ['0', '1', '2', '3'] as const;

export function defaultSerialPortPlaceholder(hostOs?: string): string {
  const normalized = (hostOs ?? '').toLowerCase();
  if (normalized === 'windows' || normalized === 'win32') {
    return 'COM3';
  }
  if (normalized === 'macos' || normalized === 'darwin') {
    return '/dev/cu.usbmodem14101';
  }
  return '/dev/ttyACM0';
}

export function pickNextUnusedChannel(
  family: DriverFamilyId,
  candidates: readonly string[],
  existingProfiles: readonly SavedConnectionProfile[],
  excludeProfileId?: string,
  fallback = '0',
): string {
  const usedChannels = new Set<string>();
  for (const p of existingProfiles) {
    if (p.driverFamily === family && p.id !== excludeProfileId) {
      usedChannels.add(p.adapterChannel.trim());
    }
  }
  for (const cand of candidates) {
    const trimmed = cand.trim();
    if (trimmed && !usedChannels.has(trimmed)) {
      return trimmed;
    }
  }
  return candidates[0]?.trim() || fallback;
}

export function pickNextUnusedSerialPort(
  candidates: readonly string[],
  existingProfiles: readonly SavedConnectionProfile[],
  excludeProfileId?: string,
  fallback = 'COM3',
): string {
  const usedPorts = new Set<string>();
  for (const p of existingProfiles) {
    if (p.driverFamily === 'slcan' && p.id !== excludeProfileId) {
      const raw = p.serialPort.trim();
      const clean = raw.startsWith('slcan:') ? raw.slice(6) : raw;
      if (clean) usedPorts.add(clean);
    }
  }
  for (const cand of candidates) {
    const raw = cand.trim();
    const clean = raw.startsWith('slcan:') ? raw.slice(6) : raw;
    if (clean && !usedPorts.has(clean)) {
      return clean;
    }
  }
  const first = candidates[0]?.trim();
  const firstClean = first
    ? first.startsWith('slcan:')
      ? first.slice(6).trim()
      : first
    : fallback;
  return firstClean || fallback;
}

export function createDefaultConnectionProfiles(): SavedConnectionProfile[] {
  // Empty by default: user adds their own hardware/vcan interfaces (mock is strictly opt-in)
  return [];
}

export function resolveDeviceIdForProfile(profile: SavedConnectionProfile): string {
  switch (profile.driverFamily) {
    case 'slcan': {
      const port = profile.serialPort.trim() || '/dev/ttyUSB0';
      return port.startsWith('slcan:') ? port : `slcan:${port}`;
    }
    case 'pcan': {
      const ch = profile.adapterChannel.trim() || 'PCAN_USBBUS1';
      return ch.startsWith('pcan:') ? ch : `pcan:${ch}`;
    }
    case 'kvaser': {
      const ch = profile.adapterChannel.trim() || '0';
      return ch.startsWith('kvaser:') ? ch : `kvaser:${ch}`;
    }
    case 'vector_xl': {
      const ch = profile.adapterChannel.trim() || '0';
      return ch.startsWith('vector_xl:') ? ch : `vector_xl:${ch}`;
    }
    case 'socketcan': {
      const iface = profile.adapterChannel.trim() || 'vcan0';
      return iface.startsWith('socketcan:') ? iface : `socketcan:${iface}`;
    }
    case 'cansub': {
      // adapterChannel carries the full descriptor id "cansub:<devid>@<ch>".
      const ch = profile.adapterChannel.trim();
      return ch.startsWith('cansub:') ? ch : `cansub:${ch}`;
    }
    case 'remote_direct':
      return `remote_direct:${profile.remoteHost?.trim() ?? ''}`;
    case 'remote_cloud':
      return `remote_cloud:${profile.cloudStreamId?.trim() ?? ''}`;
    case 'gs_usb': {
      const ch = profile.adapterChannel.trim() || '0';
      return ch.startsWith('gs_usb:') ? ch : `gs_usb:${ch}`;
    }
    case 'mock':
    default: {
      const ch = profile.adapterChannel.trim() || 'mock0';
      return ch.startsWith('mock:') ? ch : `mock:${ch}`;
    }
  }
}

export function buildChannelConfigForProfile(
  profile: SavedConnectionProfile,
  overrideListenOnly?: boolean,
): { deviceId: string; config: ChannelConfigDto } {
  const deviceId = resolveDeviceIdForProfile(profile);
  const enableFd = profile.driverFamily === 'slcan' ? false : profile.enableFd;
  const remote = profile.driverFamily === 'remote_direct' || profile.driverFamily === 'remote_cloud';
  // remote_direct: no local lock (TX gate = Arm, default disarmed; the real lock lives on the agent).
  // remote_cloud never transmits, so it stays Listen-Only.
  const listenOnly = remote
    ? profile.driverFamily === 'remote_cloud'
    : overrideListenOnly !== undefined
      ? overrideListenOnly
      : profile.listenOnly;

  const config: ChannelConfigDto = {
    busId: clampBusId(profile.busId),
    bitrate: profile.bitrate,
    dataBitrate: enableFd ? profile.dataBitrate : profile.bitrate,
    enableFd,
    listenOnly,
    requireHardwareListenOnly:
      !remote && profile.driverFamily !== 'mock' && profile.requireHardwareListenOnly === true,
    mockFpsPreset: profile.driverFamily === 'mock' ? profile.mockFpsPreset : null,
    driverFamily: profile.driverFamily,
    serialPort:
      profile.driverFamily === 'slcan'
        ? (() => {
            const raw = profile.serialPort.trim();
            if (!raw) return null;
            return raw.startsWith('slcan:') ? raw.slice(6) : raw;
          })()
        : null,
    serialBaudRate:
      profile.driverFamily === 'slcan' ? profile.serialBaudRate : null,
    serialDtrRts: profile.driverFamily === 'slcan' ? profile.serialDtrRts : null,
    adapterChannel: profile.adapterChannel.trim() || null,
  };
  if (profile.driverFamily === 'cansub') {
    config.networkHost = profile.networkHost?.trim() || null;
    config.networkDeviceId = profile.networkDeviceId?.trim() || null;
    config.networkAcceptAnyDevice = profile.networkAcceptAnyDevice === true;
  } else if (profile.driverFamily === 'remote_direct') {
    config.networkHost = profile.remoteHost?.trim() || null;
    config.remoteToken = getRemoteToken(profile.id);
    config.remoteTlsFingerprint = profile.remoteTlsFingerprint?.trim() || null;
  } else if (profile.driverFamily === 'remote_cloud') {
    const session = readCloudSession();
    if (!session) throw new Error(CLOUD_LOGIN_REQUIRED);
    config.networkHost = session.baseUrl;
    config.remoteToken = session.token;
  }

  return { deviceId, config };
}

function loadInitialProfiles(): SavedConnectionProfile[] {
  if (typeof window === 'undefined') {
    return createDefaultConnectionProfiles();
  }
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (!raw) return createDefaultConnectionProfiles();
    const parsed = JSON.parse(raw) as unknown;
    if (Array.isArray(parsed) && parsed.length > 0) {
      return (parsed as SavedConnectionProfile[]).map((p) => ({
        ...p,
        databaseIds: Array.isArray(p.databaseIds) ? p.databaseIds : [],
      }));
    }
  } catch {
    // Ignore corrupted storage
  }
  return createDefaultConnectionProfiles();
}

function persistProfilesToStorage(profiles: readonly SavedConnectionProfile[]): void {
  if (typeof window === 'undefined') return;
  try {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(profiles));
  } catch {
    // Ignore quota errors
  }
}

const initialProfiles = loadInitialProfiles();

let currentState: ConnectionStoreState = {
  profiles: initialProfiles,
  selectedProfileId: initialProfiles[0]?.id ?? null,
  probeReport: null,
};

const listeners = new Set<() => void>();

function emitChange(): void {
  for (const fn of listeners) {
    fn();
  }
}

export const connectionStore = {
  subscribe(listener: () => void): () => void {
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
    };
  },

  getState(): ConnectionStoreState {
    return currentState;
  },

  setProbeReport(report: DriverProbeReportDto | null): void {
    currentState = {
      ...currentState,
      probeReport: report,
    };
    emitChange();
  },

  selectProfile(id: string | null): void {
    if (currentState.selectedProfileId === id) return;
    currentState = {
      ...currentState,
      selectedProfileId: id,
    };
    emitChange();
  },

  upsertProfile(profile: SavedConnectionProfile): void {
    const resolved: SavedConnectionProfile = {
      ...profile,
      deviceId: resolveDeviceIdForProfile(profile),
      busId: clampBusId(profile.busId),
      databaseIds: Array.isArray(profile.databaseIds) ? [...profile.databaseIds] : [],
    };

    // Find all profiles other than the one being saved
    const others = currentState.profiles.filter((p) => p.id !== resolved.id);

    // Calculate which busIds are currently occupied by non-colliding others plus the new profile
    const occupiedBusIds = new Set<number>();
    occupiedBusIds.add(resolved.busId);
    for (const p of others) {
      if (p.busId !== resolved.busId) {
        occupiedBusIds.add(p.busId);
      }
    }

    let nextCandidateSlot = 0;
    const getNextFreeSlot = (): number => {
      while (nextCandidateSlot <= MAX_BUS_ID) {
        if (!occupiedBusIds.has(nextCandidateSlot)) {
          occupiedBusIds.add(nextCandidateSlot);
          return nextCandidateSlot;
        }
        nextCandidateSlot++;
      }
      return resolved.busId;
    };

    // Shift colliding other profiles to free slots so no two profiles share the same busId
    const shiftedOthers = others.map((p) => {
      if (p.busId === resolved.busId) {
        const nextSlot = getNextFreeSlot();
        return { ...p, busId: nextSlot };
      }
      return p;
    });

    const nextProfiles = [...shiftedOthers, resolved];
    const isNew = !currentState.profiles.some((p) => p.id === resolved.id);

    persistProfilesToStorage(nextProfiles);
    currentState = {
      ...currentState,
      profiles: nextProfiles,
      selectedProfileId: resolved.id,
    };
    emitChange();

    logUiDebugEvent({
      severity: 'info',
      category: 'CONN',
      action: isNew ? 'conn.profile.create' : 'conn.profile.update',
      busId: resolved.busId,
      title: `${isNew ? 'Profile Created' : 'Profile Updated'}: ${resolved.name}`,
      details: `Driver: ${resolved.driverFamily}, Channel: ${resolved.adapterChannel || resolved.serialPort}, Device: ${resolved.deviceId}`,
    });
  },

  removeProfile(id: string): void {
    const target = currentState.profiles.find((p) => p.id === id);
    const nextProfiles = currentState.profiles.filter((p) => p.id !== id);
    deleteRemoteToken(id);
    persistProfilesToStorage(nextProfiles);
    currentState = {
      ...currentState,
      profiles: nextProfiles,
      selectedProfileId:
        currentState.selectedProfileId === id
          ? (nextProfiles[0]?.id ?? null)
          : currentState.selectedProfileId,
    };
    emitChange();

    if (target) {
      logUiDebugEvent({
        severity: 'info',
        category: 'CONN',
        action: 'conn.profile.delete',
        busId: target.busId,
        title: `Profile Deleted: ${target.name}`,
        details: `Driver: ${target.driverFamily}, Bus: ${target.busId + 1}`,
      });
    }
  },

  setProfiles(profiles: readonly SavedConnectionProfile[]): void {
    const normalized = profiles.map((p) => ({
      ...p,
      deviceId: resolveDeviceIdForProfile(p),
      databaseIds: Array.isArray(p.databaseIds) ? [...p.databaseIds] : [],
    }));
    persistProfilesToStorage(normalized);
    currentState = {
      ...currentState,
      profiles: normalized,
      selectedProfileId: normalized[0]?.id ?? null,
    };
    emitChange();
  },

  setProfileDatabases(profileId: string, databaseIds: readonly string[]): void {
    const nextProfiles = currentState.profiles.map((p) =>
      p.id === profileId ? { ...p, databaseIds: [...databaseIds] } : p
    );
    persistProfilesToStorage(nextProfiles);
    currentState = {
      ...currentState,
      profiles: nextProfiles,
    };
    emitChange();
  },

  resetToDefaults(): void {
    const defaults = createDefaultConnectionProfiles();
    connectionStore.setProfiles(defaults);
  },
};

export function useConnectionStore(): ConnectionStoreState {
  return useSyncExternalStore(
    connectionStore.subscribe,
    connectionStore.getState,
    connectionStore.getState,
  );
}
