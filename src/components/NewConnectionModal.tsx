import React, { useEffect, useMemo, useState } from 'react';
import { Plug, Save, X } from 'lucide-react';
import {
  DATA_BITRATES_FD,
  isCansubBitrateSupported,
  isCansubFdAvailable,
  nearestCansubDataBitrate,
  KVASER_ADAPTER_CHANNELS,
  MAX_BUS_ID,
  NOMINAL_BITRATES,
  PCAN_DEFAULT_CHANNEL,
  getDetectedChannels,
  pcanCandidateChannels,
  SERIAL_BAUD_RATES,
  VECTOR_XL_ADAPTER_CHANNELS,
  defaultSerialPortPlaceholder,
  pickNextUnusedChannel,
  pickNextUnusedSerialPort,
  type SavedConnectionProfile,
  buildChannelConfigForProfile,
  clampBusId,
  connectionStore,
  findNextFreeBusId,
  resolveDeviceIdForProfile,
  useConnectionStore,
} from '../store/connectionStore';
import { describeTxError } from '../store/busTxControl';
import { apiArmActiveBus, apiConnectBus, apiProbeDrivers } from '../services/ipcClient';
import { telemetryStore } from '../store/telemetryStore';
import { useI18n, type TranslationKey } from '../i18n';
import type { DeviceDescriptorDto, DriverFamilyId } from '../types/hal';
import type { StatusBanner } from './TopBar';
import { CansubFields, type CansubNetworkConfig } from './connection/CansubFields';
import {
  RemoteDirectFields,
  isRemoteIncomplete,
  remoteListenOnly,
  remoteProfileFields,
  type RemoteDirectConfig,
} from './connection/RemoteDirectFields';
import { RemoteCloudFields, type RemoteCloudSelection } from './connection/RemoteCloudFields';
import { isRemoteFamily, setRemoteToken } from '../store/remoteTokens';
import { fingerprintTrustAction } from '../store/remoteTrust';
import { DatabaseBindingPicker } from './DatabaseBindingPicker';
import { databaseStore } from '../store/databaseStore';
import { ensureMockPresetDatabasesLoaded, syncAllBusDatabasesWithBackend } from '../utils/busDatabaseSync';

interface NewConnectionModalProps {
  devices: readonly DeviceDescriptorDto[];
  onClose: () => void;
  onStatusMessage?: (msg: StatusBanner) => void;
}

const DRIVER_OPTIONS: readonly { id: DriverFamilyId; labelKey: TranslationKey }[] = [
  { id: 'socketcan', labelKey: 'conn.driver.socketcan' },
  { id: 'gs_usb', labelKey: 'conn.driver.gs_usb' },
  { id: 'slcan', labelKey: 'conn.driver.slcan' },
  { id: 'pcan', labelKey: 'conn.driver.pcan' },
  { id: 'kvaser', labelKey: 'conn.driver.kvaser' },
  { id: 'vector_xl', labelKey: 'conn.driver.vector_xl' },
  { id: 'cansub', labelKey: 'conn.driver.cansub' },
  { id: 'remote_direct', labelKey: 'conn.driver.remote_direct' },
  { id: 'remote_cloud', labelKey: 'conn.driver.remote_cloud' },
  { id: 'mock', labelKey: 'conn.driver.mock' },
];

export const NewConnectionModal: React.FC<NewConnectionModalProps> = ({
  devices,
  onClose,
  onStatusMessage,
}) => {
  const { t } = useI18n();
  const connState = useConnectionStore();

  useEffect(() => {
    void apiProbeDrivers()
      .then((report) => {
        connectionStore.setProbeReport(report);
      })
      .catch(() => null);

    const interval = setInterval(() => {
      void apiProbeDrivers()
        .then((report) => {
          connectionStore.setProbeReport(report);
        })
        .catch(() => null);
    }, 5000);

    return () => clearInterval(interval);
  }, []);

  // Find next free busId (0..255)
  const usedBuses = useMemo(() => new Set(connState.profiles.map((p) => p.busId)), [connState.profiles]);
  const maxUsedBusId = useMemo(
    () => connState.profiles.reduce((max, p) => Math.max(max, p.busId), 0),
    [connState.profiles],
  );
  const initialBusId = findNextFreeBusId(connState.profiles);

  const detectedSocketCan = devices.find((d) => d.driverId === 'socketcan');
  const isLinux = connState.probeReport?.hostOs === 'linux';
  const hasSocketCan = Boolean(detectedSocketCan) || isLinux;

  const gsUsbFamily = connState.probeReport?.families.find((f) => f.familyId === 'gs_usb');
  const hasGsUsb = Boolean(
    gsUsbFamily?.installed ||
    gsUsbFamily?.hardwarePresent ||
    connState.probeReport?.usbDevices?.some((u) => u.matchedFamily === 'gs_usb'),
  );

  const initialFamily: DriverFamilyId = hasSocketCan
    ? 'socketcan'
    : hasGsUsb
      ? 'gs_usb'
      : (connState.probeReport?.serialPorts?.length ?? 0) > 0
        ? 'slcan'
        : 'pcan';

  const serialCandidates = (connState.probeReport?.serialPorts ?? []).map((s) => s.portName);
  const initialSerialPort = pickNextUnusedSerialPort(
    serialCandidates,
    connState.profiles,
    undefined,
    defaultSerialPortPlaceholder(connState.probeReport?.hostOs),
  );

  let initialChannel = '0';
  if (initialFamily === 'socketcan') {
    const socketcanCandidates = Array.from(
      new Set(
        [
          ...(connState.probeReport?.families.find((f) => f.familyId === 'socketcan')
            ?.detectedChannels ?? []),
          detectedSocketCan?.channelName,
          'can0',
          'vcan0',
        ].filter((x): x is string => Boolean(x)),
      ),
    );
    initialChannel = pickNextUnusedChannel(
      'socketcan',
      socketcanCandidates,
      connState.profiles,
      undefined,
      'vcan0',
    );
  } else if (initialFamily === 'gs_usb') {
    const gsUsbCandidates = Array.from(
      new Set([
        ...(gsUsbFamily?.detectedChannels ?? []),
        ...(connState.probeReport?.usbDevices ?? [])
          .filter((u) => u.matchedFamily === 'gs_usb')
          .map(
            (u) =>
              (u.suggestedChannel?.includes(':')
                ? u.suggestedChannel.split(':')[1]
                : u.suggestedChannel) || '0',
          ),
        '0',
        '1',
        '2',
        '3',
      ]),
    );
    initialChannel = pickNextUnusedChannel(
      'gs_usb',
      gsUsbCandidates,
      connState.profiles,
      undefined,
      '0',
    );
  } else if (initialFamily === 'slcan') {
    initialChannel = 'slcan0';
  } else if (initialFamily === 'pcan') {
    const pcanFamily = connState.probeReport?.families.find((f) => f.familyId === 'pcan');
    const candidates = pcanCandidateChannels(pcanFamily);
    initialChannel = pickNextUnusedChannel(
      'pcan',
      candidates,
      connState.profiles,
      undefined,
      PCAN_DEFAULT_CHANNEL,
    );
  }

  const initialName =
    initialFamily === 'socketcan'
      ? `SocketCAN (${initialChannel})`
      : initialFamily === 'gs_usb'
        ? `USB-CAN gs_usb (ch${initialChannel})`
        : initialFamily === 'slcan'
          ? `SLCAN (${initialSerialPort})`
          : `Bus ${initialBusId + 1} (${initialFamily})`;

  const [busId, setBusId] = useState<number>(initialBusId);
  const [name, setName] = useState<string>(initialName);
  const [driverFamily, setDriverFamily] = useState<DriverFamilyId>(initialFamily);
  const [adapterChannel, setAdapterChannel] = useState<string>(initialChannel);
  const [serialPort, setSerialPort] = useState<string>(initialSerialPort);
  const [serialBaudRate, setSerialBaudRate] = useState<number>(1_000_000);
  const [bitrate, setBitrate] = useState<number>(500_000);
  const [enableFd, setEnableFd] = useState<boolean>(initialFamily !== 'slcan');
  const [dataBitrate, setDataBitrate] = useState<number>(2_000_000);
  const [listenOnly, setListenOnly] = useState<boolean>(true);
  const [mockFpsPreset, setMockFpsPreset] = useState<number | null>(null);
  const [notes, setNotes] = useState<string>('');
  const [databaseIds, setDatabaseIds] = useState<string[]>(() =>
    databaseStore.getState().databases.map((d) => d.id),
  );
  const [cansubNet, setCansubNet] = useState<CansubNetworkConfig>({
    host: null,
    deviceId: null,
    acceptAny: false,
  });
  const [remoteDirect, setRemoteDirect] = useState<RemoteDirectConfig>({
    host: '',
    tls: true,
    token: '',
    fingerprint: '',
  });
  const [cloudSel, setCloudSel] = useState<RemoteCloudSelection>({
    streamId: null,
    deviceName: null,
  });
  const [busy, setBusy] = useState<boolean>(false);
  const isRemote = isRemoteFamily(driverFamily);
  const remoteIncomplete = isRemoteIncomplete(driverFamily, remoteDirect, cloudSel);

  const handleFamilyChange = (fam: DriverFamilyId): void => {
    setDriverFamily(fam);
    if (fam === 'socketcan') {
      const socketcanCandidates = Array.from(
        new Set(
          [
            ...(connState.probeReport?.families.find((f) => f.familyId === 'socketcan')
              ?.detectedChannels ?? []),
            detectedSocketCan?.channelName,
            'can0',
            'vcan0',
          ].filter((x): x is string => Boolean(x)),
        ),
      );
      const ch = pickNextUnusedChannel(
        'socketcan',
        socketcanCandidates,
        connState.profiles,
        undefined,
        'vcan0',
      );
      setAdapterChannel(ch);
      setName(`SocketCAN (${ch})`);
      setEnableFd(true);
    } else if (fam === 'gs_usb') {
      const gsFamily = connState.probeReport?.families.find((f) => f.familyId === 'gs_usb');
      const candidates = Array.from(
        new Set([
          ...(gsFamily?.detectedChannels ?? []),
          ...(connState.probeReport?.usbDevices ?? [])
            .filter((u) => u.matchedFamily === 'gs_usb')
            .map(
              (u) =>
                (u.suggestedChannel?.includes(':')
                  ? u.suggestedChannel.split(':')[1]
                  : u.suggestedChannel) || '0',
            ),
          '0',
          '1',
          '2',
          '3',
        ]),
      );
      const ch = pickNextUnusedChannel(
        'gs_usb',
        candidates,
        connState.profiles,
        undefined,
        '0',
      );
      setAdapterChannel(ch);
      setName(`USB-CAN gs_usb (ch${ch})`);
      setEnableFd(true);
    } else if (fam === 'slcan') {
      const candidates = (connState.probeReport?.serialPorts ?? []).map((s) => s.portName);
      const nextPort = pickNextUnusedSerialPort(
        candidates,
        connState.profiles,
        undefined,
        defaultSerialPortPlaceholder(connState.probeReport?.hostOs),
      );
      setEnableFd(false);
      setAdapterChannel('slcan0');
      setSerialPort(nextPort);
      setName(`SLCAN (${nextPort})`);
    } else if (fam === 'pcan') {
      const pFamily = connState.probeReport?.families.find((f) => f.familyId === 'pcan');
      const candidates = pcanCandidateChannels(pFamily);
      const ch = pickNextUnusedChannel(
        'pcan',
        candidates,
        connState.profiles,
        undefined,
        PCAN_DEFAULT_CHANNEL,
      );
      setAdapterChannel(ch);
      setName(`PCAN (${ch})`);
      setEnableFd(true);
    } else if (fam === 'kvaser') {
      const kFamily = connState.probeReport?.families.find((f) => f.familyId === 'kvaser');
      const candidates = kFamily?.detectedChannels.length
        ? kFamily.detectedChannels
        : KVASER_ADAPTER_CHANNELS;
      const ch = pickNextUnusedChannel(
        'kvaser',
        candidates,
        connState.profiles,
        undefined,
        '0',
      );
      setAdapterChannel(ch);
      setName(`Kvaser CANlib (ch${ch})`);
      setEnableFd(false);
    } else if (fam === 'vector_xl') {
      const vFamily = connState.probeReport?.families.find((f) => f.familyId === 'vector_xl');
      const candidates = vFamily?.detectedChannels.length
        ? vFamily.detectedChannels
        : VECTOR_XL_ADAPTER_CHANNELS;
      const ch = pickNextUnusedChannel(
        'vector_xl',
        candidates,
        connState.profiles,
        undefined,
        '0',
      );
      setAdapterChannel(ch);
      setName(`Vector XL (ch${ch})`);
      setEnableFd(true);
    } else if (fam === 'cansub') {
      const first = devices.find((d) => d.driverId === 'cansub');
      setAdapterChannel(first?.deviceId ?? '');
      setName(first?.displayName ?? 'CANsub');
      setCansubNet({ host: null, deviceId: null, acceptAny: false });
      setEnableFd(true);
    } else if (fam === 'remote_direct') {
      setAdapterChannel('');
      setName('Remote Agent');
      setListenOnly(true);
    } else if (fam === 'remote_cloud') {
      setAdapterChannel('');
      setName('Remote Agent (Cloud)');
      setListenOnly(true);
    } else if (fam === 'mock') {
      const ch = pickNextUnusedChannel(
        'mock',
        ['mock0', 'mock1'],
        connState.profiles,
        undefined,
        'mock0',
      );
      setAdapterChannel(ch);
      setName(`Simulator (${ch})`);
      setEnableFd(true);
      void ensureMockPresetDatabasesLoaded().then((presetIds) => {
        setDatabaseIds((prev) => Array.from(new Set([...prev, ...presetIds])));
      });
    }
  };

  // CANsub: keep nominal/data selection on a combination the device can open.
  const cansubFdBlocked = driverFamily === 'cansub' && !isCansubFdAvailable(bitrate);
  const cansubComboInvalid =
    driverFamily === 'cansub' && !isCansubBitrateSupported(bitrate, dataBitrate, enableFd);
  useEffect(() => {
    if (driverFamily !== 'cansub' || !enableFd) return;
    if (isCansubBitrateSupported(bitrate, dataBitrate, true)) return;
    const next = nearestCansubDataBitrate(bitrate, dataBitrate);
    if (next === null) setEnableFd(false);
    else setDataBitrate(next);
  }, [driverFamily, enableFd, bitrate, dataBitrate]);

  const buildProfile = (explicitDbIds?: string[]): SavedConnectionProfile => {
    const raw: SavedConnectionProfile = {
      id: `conn-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
      name: name.trim() || `Bus ${busId + 1} (${driverFamily})`,
      busId,
      driverFamily,
      deviceId: '',
      adapterChannel: adapterChannel.trim(),
      serialPort: serialPort.trim(),
      serialBaudRate,
      serialDtrRts: true,
      networkHost: driverFamily === 'cansub' ? cansubNet.host : null,
      networkDeviceId: driverFamily === 'cansub' ? cansubNet.deviceId : null,
      networkAcceptAnyDevice: driverFamily === 'cansub' ? cansubNet.acceptAny : false,
      ...remoteProfileFields(driverFamily, remoteDirect, cloudSel),
      bitrateProfileId: enableFd ? 'fd_500k_2m' : 'can_500k',
      bitrate,
      enableFd: driverFamily === 'slcan' ? false : enableFd,
      dataBitrate,
      listenOnly: isRemote ? remoteListenOnly(driverFamily) : listenOnly,
      mockFpsPreset: driverFamily === 'mock' ? mockFpsPreset : null,
      autoConnectOnProjectLoad: false,
      notes: notes.trim(),
      databaseIds: explicitDbIds ? [...explicitDbIds] : [...databaseIds],
    };
    raw.deviceId = resolveDeviceIdForProfile(raw);
    return raw;
  };

  const handleSaveOnly = async (): Promise<void> => {
    if (cansubComboInvalid || remoteIncomplete) return;
    let effectiveDbIds = [...databaseIds];
    if (driverFamily === 'mock' && effectiveDbIds.length === 0) {
      effectiveDbIds = await ensureMockPresetDatabasesLoaded();
    }
    const prof = buildProfile(effectiveDbIds);
    if (driverFamily === 'remote_direct') setRemoteToken(prof.id, remoteDirect.token);
    connectionStore.upsertProfile(prof);
    void syncAllBusDatabasesWithBackend();
    onStatusMessage?.({
      kind: 'success',
      message: t('conn.modal.createdProfile', { name: prof.name, bus: prof.busId + 1 }),
    });
    onClose();
  };

  const handleSaveAndConnect = async (): Promise<void> => {
    if (cansubComboInvalid || remoteIncomplete) return;
    setBusy(true);
    let lastProfileId: string | null = null;
    try {
      let effectiveDbIds = [...databaseIds];
      if (driverFamily === 'mock' && effectiveDbIds.length === 0) {
        effectiveDbIds = await ensureMockPresetDatabasesLoaded();
      }
      const prof = buildProfile(effectiveDbIds);
      lastProfileId = prof.id;
      if (driverFamily === 'remote_direct') setRemoteToken(prof.id, remoteDirect.token);
      connectionStore.upsertProfile(prof);
      await syncAllBusDatabasesWithBackend();
      const { deviceId, config } = buildChannelConfigForProfile(prof);
      const health = await apiConnectBus(deviceId, config);
      if (!prof.listenOnly && !isRemote) {
        const armed = await apiArmActiveBus(prof.busId, true);
        telemetryStore.upsertBusHealth(armed);
        onStatusMessage?.({
          kind: 'success',
          message: t('conn.modal.connectedArmed', { bus: prof.busId + 1, channel: armed.channelName }),
        });
      } else {
        telemetryStore.upsertBusHealth(health);
        onStatusMessage?.({
          kind: 'success',
          message: t('conn.modal.connectedListenOnly', { bus: prof.busId + 1, channel: health.channelName }),
        });
      }
      onClose();
    } catch (err) {
      const errText = describeTxError(err);
      onStatusMessage?.({
        kind: 'error',
        message: t('conn.modal.connectFailed', { bus: busId + 1, err: errText }),
        action: lastProfileId ? fingerprintTrustAction(lastProfileId, errText) : undefined,
      });
    } finally {
      setBusy(false);
    }
  };

  return (
    <div
      onClick={onClose}
      className="fixed inset-0 z-50 bg-[var(--bg-scrim)] flex items-center justify-center p-4 select-none"
    >
      <div
        onClick={(e) => e.stopPropagation()}
        style={{
          backgroundColor: 'var(--bg-panel)',
          borderColor: 'var(--border-strong)',
          color: 'var(--text-primary)',
        }}
        className="w-full max-w-[560px] border shadow-2xl flex flex-col"
      >
        {/* Header */}
        <div
          style={{
            backgroundColor: 'var(--bg-header)',
            borderBottom: '1px solid var(--border-strong)',
          }}
          className="h-[32px] px-3 flex items-center justify-between text-[12px] font-semibold"
        >
          <div className="flex items-center gap-2">
            <Plug className="w-3.5 h-3.5 text-nominal" />
            <span>{t('conn.modal.title')}</span>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="text-[var(--text-secondary)] hover:text-[var(--text-primary)] cursor-pointer"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        {/* Form Body */}
        <div className="p-3.5 space-y-3 text-[12px]">
          {/* Row 1: Bus Slot + Profile Name */}
          <div className="grid grid-cols-3 gap-2.5">
            <div>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {t('conn.modal.busSlot')}
              </label>
              <div className="flex items-center gap-1.5">
                <select
                  value={busId}
                  onChange={(e) => {
                    const b = clampBusId(Number(e.target.value));
                    setBusId(b);
                    setName(`Bus ${b + 1} Connection`);
                  }}
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="flex-1 min-w-0 h-[26px] px-2 border text-[11px] font-mono focus:outline-none"
                >
                  {Array.from(
                    {
                      length:
                        Math.min(
                          MAX_BUS_ID,
                          Math.max(15, maxUsedBusId + 4, busId + 2),
                        ) + 1,
                    },
                    (_, b) => (
                      <option key={b} value={b}>
                        Bus {b + 1} {usedBuses.has(b) ? t('conn.modal.busConfigured') : t('conn.modal.busFree')}
                      </option>
                    ),
                  )}
                </select>
                <input
                  type="number"
                  min={1}
                  max={MAX_BUS_ID + 1}
                  value={busId + 1}
                  onChange={(e) => {
                    const val = parseInt(e.target.value, 10);
                    if (Number.isFinite(val)) {
                      const b = clampBusId(val - 1);
                      setBusId(b);
                      setName(`Bus ${b + 1} Connection`);
                    }
                  }}
                  title="Direct Bus Number (1..256)"
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-14 h-[26px] px-1.5 border text-[11px] font-mono text-center focus:outline-none"
                />
              </div>
            </div>

            <div className="col-span-2">
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {t('conn.modal.connName')}
              </label>
              <input
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="EV Powertrain CAN"
                style={{
                  backgroundColor: 'var(--bg-input)',
                  borderColor: 'var(--border-strong)',
                  color: 'var(--text-primary)',
                }}
                className="w-full h-[26px] px-2 border text-[12px] focus:outline-none"
              />
            </div>
          </div>

          {/* Row 2: Driver Family & Port */}
          <div className="grid grid-cols-2 gap-2.5">
            <div>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {t('conn.modal.driverFamily')}
              </label>
              <select
                value={driverFamily}
                onChange={(e) => handleFamilyChange(e.target.value as DriverFamilyId)}
                style={{
                  backgroundColor: 'var(--bg-input)',
                  borderColor: 'var(--border-strong)',
                  color: 'var(--text-primary)',
                }}
                className="w-full h-[26px] px-2 border text-[11px] focus:outline-none"
              >
                {DRIVER_OPTIONS.map((opt) => (
                  <option key={opt.id} value={opt.id}>
                    {t(opt.labelKey)}
                  </option>
                ))}
              </select>
            </div>

            {!isRemote && (
            <div>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {driverFamily === 'slcan'
                  ? t('conn.modal.channelSerialPort')
                  : driverFamily === 'pcan'
                    ? t('conn.modal.channelPcan')
                    : driverFamily === 'kvaser'
                      ? t('conn.modal.channelKvaser')
                      : driverFamily === 'socketcan'
                        ? t('conn.modal.channelInterface')
                        : driverFamily === 'cansub'
                          ? t('conn.modal.channelCansub')
                        : t('conn.modal.channelDevice')}
              </label>

              {driverFamily === 'slcan' ? (
                <div className="flex gap-1">
                  <input
                    type="text"
                    value={serialPort}
                    onChange={(e) => setSerialPort(e.target.value)}
                    placeholder="COM3 or /dev/ttyUSB0"
                    style={{
                      backgroundColor: 'var(--bg-input)',
                      borderColor: 'var(--border-strong)',
                      color: 'var(--text-primary)',
                    }}
                    className="flex-1 h-[26px] px-2 border text-[11px] font-mono focus:outline-none"
                  />
                  <select
                    value={serialBaudRate}
                    onChange={(e) => setSerialBaudRate(Number(e.target.value))}
                    style={{
                      backgroundColor: 'var(--bg-input)',
                      borderColor: 'var(--border-strong)',
                      color: 'var(--text-primary)',
                    }}
                    className="h-[26px] px-1 border text-[10px] font-mono focus:outline-none"
                  >
                    {SERIAL_BAUD_RATES.map((br) => (
                      <option key={br} value={br}>
                        {Math.round(br / 1000)}k
                      </option>
                    ))}
                  </select>
                </div>
              ) : driverFamily === 'pcan' ? (
                <select
                  value={adapterChannel}
                  onChange={(e) => setAdapterChannel(e.target.value)}
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-full h-[26px] px-2 border text-[11px] font-mono focus:outline-none"
                >
                  {(() => {
                    const detected = getDetectedChannels(
                      connState.probeReport?.families.find((f) => f.familyId === 'pcan'),
                    );
                    return (
                      <>
                        {detected.length === 0 && (
                          <option value="" disabled>
                            {t('conn.pcan.noneDetected')}
                          </option>
                        )}
                        {detected.length === 0 && adapterChannel && (
                          <option value={adapterChannel}>{adapterChannel}</option>
                        )}
                        {detected.map((c) => (
                          <option
                            key={c.channelId}
                            value={c.channelId}
                            style={c.occupied ? { color: 'var(--status-warn)' } : undefined}
                          >
                            {c.label}
                            {c.occupied ? ` · ${t('conn.pcan.inUse')}` : ''}
                          </option>
                        ))}
                      </>
                    );
                  })()}
                </select>
              ) : driverFamily === 'kvaser' ? (
                <select
                  value={adapterChannel}
                  onChange={(e) => setAdapterChannel(e.target.value)}
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-full h-[26px] px-2 border text-[11px] font-mono focus:outline-none"
                >
                  {KVASER_ADAPTER_CHANNELS.map((ch) => (
                    <option key={ch} value={ch}>
                      Channel {ch}
                    </option>
                  ))}
                </select>
              ) : driverFamily === 'cansub' ? (
                <input
                  type="text"
                  value={adapterChannel}
                  readOnly
                  placeholder="cansub:aabbccdd@1"
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-full h-[26px] px-2 border text-[11px] font-mono tabular-nums focus:outline-none"
                />
              ) : driverFamily === 'vector_xl' ? (
                <select
                  value={adapterChannel}
                  onChange={(e) => setAdapterChannel(e.target.value)}
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-full h-[26px] px-2 border text-[11px] font-mono focus:outline-none"
                >
                  {VECTOR_XL_ADAPTER_CHANNELS.map((ch) => (
                    <option key={ch} value={ch}>
                      Vector XL Channel {ch}
                    </option>
                  ))}
                </select>
              ) : (
                <div>
                  <input
                    type="text"
                    value={adapterChannel}
                    onChange={(e) => setAdapterChannel(e.target.value)}
                    placeholder={
                      driverFamily === 'socketcan'
                        ? 'vcan0 or can0'
                        : driverFamily === 'mock'
                          ? 'mock0'
                          : '0'
                    }
                    style={{
                      backgroundColor: 'var(--bg-input)',
                      borderColor: 'var(--border-strong)',
                      color: 'var(--text-primary)',
                    }}
                    className="w-full h-[26px] px-2 border text-[11px] font-mono focus:outline-none"
                  />
                  {(() => {
                    const familyStatus = connState.probeReport?.families.find(
                      (f) => f.familyId === driverFamily,
                    );
                    let quickOptions: string[] = [];

                    if (driverFamily === 'socketcan') {
                      quickOptions = Array.from(
                        new Set([
                          'can0',
                          'vcan0',
                          ...(familyStatus?.detectedChannels ?? []),
                          ...devices
                            .filter((d) => d.driverId === 'socketcan')
                            .map((d) => d.channelName),
                        ]),
                      );
                    } else if (driverFamily === 'gs_usb') {
                      quickOptions = Array.from(
                        new Set([
                          ...(familyStatus?.detectedChannels ?? []),
                          ...(connState.probeReport?.usbDevices ?? [])
                            .filter((u) => u.matchedFamily === 'gs_usb')
                            .map((u) => {
                              const sc = u.suggestedChannel;
                              return (sc?.includes(':') ? sc.split(':')[1] : sc) || '0';
                            }),
                          '0',
                          '1',
                        ]),
                      );
                    } else if (
                      familyStatus?.detectedChannels &&
                      familyStatus.detectedChannels.length > 0
                    ) {
                      quickOptions = Array.from(new Set(familyStatus.detectedChannels));
                    }

                    if (quickOptions.length === 0) return null;

                    return (
                      <div className="flex flex-wrap items-center gap-1 mt-1 text-[10px] font-mono">
                        <span className="text-[var(--text-muted)] text-[9px]">
                          {t('conn.modal.quickLabel')}
                        </span>
                        {quickOptions.map((opt) => {
                          const detail = familyStatus?.channelDetails?.find(
                            (cd) => cd.channelId === opt,
                          );
                          const isCurrent = adapterChannel === opt;
                          return (
                            <button
                              key={opt}
                              type="button"
                              onClick={() => {
                                setAdapterChannel(opt);
                                setName((prev) => {
                                  if (driverFamily === 'socketcan') {
                                    return prev.startsWith('SocketCAN') || prev.startsWith('Bus')
                                      ? `SocketCAN (${opt})`
                                      : prev;
                                  }
                                  if (driverFamily === 'gs_usb') {
                                    return prev.startsWith('USB-CAN') || prev.startsWith('Bus')
                                      ? `USB-CAN gs_usb (ch${opt})`
                                      : prev;
                                  }
                                  return prev.startsWith('Bus')
                                    ? `${driverFamily.toUpperCase()} (${opt})`
                                    : prev;
                                });
                              }}
                              title={
                                detail
                                  ? `${detail.label} [${detail.state.toUpperCase()}] ${
                                      detail.supportsFd ? 'CAN-FD' : 'CC'
                                    }`
                                  : undefined
                              }
                              className={`px-1.5 py-0.2 border rounded cursor-pointer ${
                                isCurrent
                                  ? 'bg-[var(--status-nominal-bg)] border-[var(--status-nominal-border)] text-nominal font-bold'
                                  : 'bg-[var(--bg-panel)] border-[var(--border-strong)] text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                              }`}
                            >
                              {opt}
                              {detail && (
                                <span className="ml-1 text-[8.5px] opacity-70">
                                  [{detail.state}]
                                </span>
                              )}
                            </button>
                          );
                        })}
                      </div>
                    );
                  })()}
                </div>
              )}
            </div>
            )}
          </div>

          {driverFamily === 'remote_direct' && (
            <RemoteDirectFields value={remoteDirect} onChange={setRemoteDirect} />
          )}
          {driverFamily === 'remote_cloud' && (
            <RemoteCloudFields value={cloudSel} onChange={setCloudSel} />
          )}
          {isRemote && (
            <div className="text-[11px] text-[var(--text-muted)]">{t('conn.remote.readOnlyNote')}</div>
          )}

          {driverFamily === 'cansub' && (
            <CansubFields
              discovered={devices.filter((d) => d.driverId === 'cansub')}
              selectedDeviceId={adapterChannel}
              onSelect={(d, net) => {
                setAdapterChannel(d.deviceId);
                setName(d.displayName);
                setCansubNet(net);
              }}
            />
          )}

          {/* Row 3: Bitrate & CAN-FD settings */}
          {!isRemote && (
          <div className="grid grid-cols-2 gap-2.5">
            <div>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {t('conn.modal.nominalBitrate')}
              </label>
              <select
                value={bitrate}
                onChange={(e) => setBitrate(Number(e.target.value))}
                style={{
                  backgroundColor: 'var(--bg-input)',
                  borderColor: 'var(--border-strong)',
                  color: 'var(--text-primary)',
                }}
                className="w-full h-[26px] px-2 border text-[11px] font-mono tabular-nums focus:outline-none"
              >
                {NOMINAL_BITRATES.map((nb) => (
                  <option key={nb.value} value={nb.value}>
                    {nb.label}
                  </option>
                ))}
              </select>
            </div>

            <div>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {t('conn.modal.fdDataBitrate')}
              </label>
              <div className="flex items-center gap-1.5">
                <label className="inline-flex items-center gap-1 text-[11px] cursor-pointer">
                  <input
                    type="checkbox"
                    checked={enableFd && driverFamily !== 'slcan' && !cansubFdBlocked}
                    disabled={driverFamily === 'slcan' || cansubFdBlocked}
                    title={cansubFdBlocked ? t('conn.modal.cansubFdUnavailable') : undefined}
                    onChange={(e) => setEnableFd(e.target.checked)}
                    className="accent-nominal cursor-pointer"
                  />
                  <span>FD</span>
                </label>
                <select
                  value={dataBitrate}
                  disabled={!enableFd || driverFamily === 'slcan' || cansubFdBlocked}
                  onChange={(e) => setDataBitrate(Number(e.target.value))}
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="flex-1 h-[26px] px-2 border text-[11px] font-mono tabular-nums focus:outline-none disabled:opacity-50"
                >
                  {DATA_BITRATES_FD.map((db) => {
                    const unsupported =
                      driverFamily === 'cansub' && !isCansubBitrateSupported(bitrate, db.value, true);
                    return (
                      <option key={db.value} value={db.value} disabled={unsupported}>
                        {unsupported ? `${db.label} - ${t('conn.modal.cansubDataUnsupported')}` : db.label}
                      </option>
                    );
                  })}
                </select>
              </div>
            </div>
          </div>

          )}

          {/* Row 4: Mock Pacing & Bus Mode (Listen-Only vs Active) */}
          <div className="grid grid-cols-2 gap-2.5">
            {!isRemote && (
            <div>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {t('conn.modal.safetyMode')}
              </label>
              <div
                style={{ borderColor: 'var(--border-strong)' }}
                className="h-[26px] border flex overflow-hidden rounded-sm"
              >
                <button
                  type="button"
                  onClick={() => setListenOnly(true)}
                  style={{
                    backgroundColor: listenOnly ? 'var(--bg-header)' : 'var(--bg-input)',
                    color: listenOnly ? 'var(--text-primary)' : 'var(--text-muted)',
                  }}
                  className="flex-1 h-full text-[11px] font-medium cursor-pointer"
                >
                  {t('conn.modal.listenOnlySafe')}
                </button>
                <button
                  type="button"
                  onClick={() => setListenOnly(false)}
                  style={{
                    backgroundColor: !listenOnly
                      ? 'var(--status-warn-bg)'
                      : 'var(--bg-input)',
                    color: !listenOnly ? 'var(--status-warn)' : 'var(--text-muted)',
                    borderLeft: '1px solid var(--border-strong)',
                  }}
                  className="flex-1 h-full text-[11px] font-medium cursor-pointer"
                >
                  {t('conn.modal.activeTxAck')}
                </button>
              </div>
            </div>
            )}

            <div className={isRemote ? 'col-span-2' : ''}>
              <label className="block text-[11px] text-[var(--text-secondary)] mb-1">
                {driverFamily === 'mock' ? t('conn.modal.mockPacing') : t('conn.modal.notes')}
              </label>
              {driverFamily === 'mock' ? (
                <select
                  value={mockFpsPreset === null ? 'calm' : String(mockFpsPreset)}
                  onChange={(e) =>
                    setMockFpsPreset(
                      e.target.value === 'calm' ? null : Number(e.target.value),
                    )
                  }
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-full h-[26px] px-2 border text-[11px] font-mono tabular-nums focus:outline-none"
                >
                  <option value="calm">{t('conn.editor.pacingCalm')}</option>
                  <option value="475">{t('conn.editor.pacingNominal')}</option>
                  <option value="1000">{t('conn.editor.pacingBench1k')}</option>
                  <option value="10000">{t('conn.editor.pacingStress10k')}</option>
                  <option value="25000">{t('conn.editor.pacingStress25k')}</option>
                  <option value="50000">{t('conn.editor.pacingStress50k')}</option>
                </select>
              ) : (
                <input
                  type="text"
                  value={notes}
                  onChange={(e) => setNotes(e.target.value)}
                  placeholder={t('conn.modal.notesPlaceholder')}
                  style={{
                    backgroundColor: 'var(--bg-input)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-primary)',
                  }}
                  className="w-full h-[26px] px-2 border text-[11px] focus:outline-none"
                />
              )}
            </div>
          </div>

          <div className="mt-3">
            <DatabaseBindingPicker
              selectedIds={databaseIds}
              onChange={setDatabaseIds}
              disabled={busy}
            />
          </div>
        </div>

        {/* Footer Actions */}
        <div
          style={{
            backgroundColor: 'var(--bg-header)',
            borderTop: '1px solid var(--border-strong)',
          }}
          className="h-[42px] px-3.5 flex items-center justify-between"
        >
          <button
            type="button"
            onClick={onClose}
            style={{
              backgroundColor: 'var(--bg-panel)',
              borderColor: 'var(--border-strong)',
              color: 'var(--text-secondary)',
            }}
            className="h-[26px] px-3 border text-[11px] hover:text-[var(--text-primary)] cursor-pointer"
          >
            {t('conn.modal.cancel')}
          </button>

          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={busy || cansubComboInvalid || remoteIncomplete}
              onClick={handleSaveOnly}
              style={{
                backgroundColor: 'var(--bg-panel)',
                borderColor: 'var(--border-strong)',
                color: 'var(--text-primary)',
              }}
              className="h-[26px] px-3 border flex items-center gap-1.5 text-[11px] font-medium hover:border-[var(--text-secondary)] cursor-pointer"
            >
              <Save className="w-3 h-3 text-[var(--text-secondary)]" />
              <span>{t('conn.modal.saveProfile')}</span>
            </button>

            <button
              type="button"
              disabled={busy || cansubComboInvalid || remoteIncomplete}
              onClick={() => void handleSaveAndConnect()}
              style={{
                backgroundColor: 'var(--status-nominal-bg)',
                borderColor: 'var(--status-nominal-border)',
                color: 'var(--text-primary)',
              }}
              className="h-[26px] px-3.5 border flex items-center gap-1.5 text-[11px] font-semibold hover:opacity-90 cursor-pointer"
            >
              <Plug className="w-3 h-3 text-nominal" />
              <span>{t('conn.modal.saveAndConnect')}</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
