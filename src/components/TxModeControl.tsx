import React, { useCallback, useEffect, useId, useRef, useState } from 'react';
import { Loader2, ShieldAlert, ShieldCheck } from 'lucide-react';
import { useI18n } from '../i18n';
import { clearPanicLatch, describeTxError, disarmAllBuses, setBusTxArmed } from '../store/busTxControl';
import { EnforcementBadge } from './EnforcementBadge';
import { databaseStore } from '../store/databaseStore';
import { useTelemetryHeader } from '../store/telemetryStore';
import type { BusHealthDto } from '../types/hal';
import { isRemoteDirectBus, remoteArmBlock } from '../store/remoteBusMode';

type AggregateKind = 'noBus' | 'passive' | 'active' | 'locked';

const errText = describeTxError;

/**
 * Global TX mode indicator + control (TopBar right corner). Always visible. Arming requires an
 * explicit in-popover confirmation; disarming is immediate. Panic Stop remains a separate button.
 */
export const TxModeControl: React.FC = () => {
  const { t } = useI18n();
  const header = useTelemetryHeader();
  const [open, setOpen] = useState(false);
  const [confirmBus, setConfirmBus] = useState<number | null>(null);
  const [pending, setPending] = useState<ReadonlySet<number>>(new Set());
  const [errors, setErrors] = useState<Readonly<Record<number, string>>>({});
  const rootRef = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const popId = useId();

  const connected = header.buses.filter((b) => b.connected);
  const armedCount = connected.filter((b) => b.txArmed).length;
  const total = connected.length;
  const kind: AggregateKind =
    header.txPanicLatched && armedCount === 0
      ? 'locked'
      : total === 0
        ? 'noBus'
        : armedCount > 0
          ? 'active'
          : 'passive';

  const latched = header.txPanicLatched;

  const onClearPanic = async (): Promise<void> => {
    try {
      await clearPanicLatch();
      setErrors({});
    } catch (err) {
      setErrors((prev) => ({ ...prev, [connected[0]?.busId ?? 0]: errText(err) }));
    }
  };

  const close = useCallback((): void => {
    setOpen(false);
    setConfirmBus(null);
  }, []);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent): void => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) close();
    };
    const onKey = (e: KeyboardEvent): void => {
      if (e.key === 'Escape') {
        close();
        btnRef.current?.focus();
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [open, close]);

  const setPendingFor = (busId: number, on: boolean): void => {
    setPending((prev) => {
      const next = new Set(prev);
      if (on) next.add(busId);
      else next.delete(busId);
      return next;
    });
  };

  const applyMode = async (busId: number, armed: boolean): Promise<void> => {
    setPendingFor(busId, true);
    setErrors((prev) => {
      const { [busId]: _drop, ...rest } = prev;
      return rest;
    });
    try {
      await setBusTxArmed(busId, armed);
    } catch (err) {
      setErrors((prev) => ({ ...prev, [busId]: errText(err) }));
    } finally {
      setPendingFor(busId, false);
      setConfirmBus(null);
    }
  };

  const onDisarmAll = async (): Promise<void> => {
    const ids = connected.filter((b) => b.txArmed).map((b) => b.busId);
    ids.forEach((id) => setPendingFor(id, true));
    try {
      await disarmAllBuses();
      setErrors({});
    } catch (err) {
      setErrors((prev) => ({ ...prev, [ids[0] ?? 0]: errText(err) }));
    } finally {
      ids.forEach((id) => setPendingFor(id, false));
    }
  };

  const label =
    latched
      ? t('sec.tx.panicLatched')
      : kind === 'noBus'
      ? t('shell.tx.noBus')
      : kind === 'locked'
        ? t('shell.tx.locked')
        : kind === 'active'
          ? t('shell.tx.active', { armed: armedCount, total })
          : t('shell.tx.passive');

  const tone =
    kind === 'active'
      ? { bg: 'var(--status-warn)', border: 'var(--status-warn)', color: 'var(--text-on-accent)' }
      : kind === 'locked'
        ? { bg: 'var(--status-critical-bg)', border: 'var(--status-critical)', color: 'var(--status-critical)' }
        : kind === 'passive'
          ? { bg: 'var(--status-nominal-bg)', border: 'var(--status-nominal-border)', color: 'var(--status-nominal)' }
          : { bg: 'var(--bg-panel)', border: 'var(--border-strong)', color: 'var(--text-secondary)' };

  const busLabel = (b: BusHealthDto): string =>
    t('shell.tx.busLine', { bus: b.busId + 1, channel: b.channelName });

  const armBlock = (b: BusHealthDto): 'hw' | 'sw' | null =>
    isRemoteDirectBus(b.deviceId) ? remoteArmBlock(b.agentHwAllowTx, b.agentSwAllowTx) : null;

  const modeBadge = (b: BusHealthDto): { text: string; cls: string } =>
    isRemoteDirectBus(b.deviceId)
      ? b.agentHwAllowTx === true
        ? { text: t('conn.remote.hw.ack'), cls: 'text-nominal border-[var(--status-nominal-border)]' }
        : { text: t('conn.remote.hw.listenOnly'), cls: 'text-warn border-[var(--status-warn-border)]' }
      : b.txArmed
      ? { text: t('shell.tx.mode.active'), cls: 'bg-warn text-on-accent border-warn' }
      : b.listenOnly
        ? { text: t('shell.tx.mode.listenOnly'), cls: 'text-nominal border-[var(--status-nominal-border)]' }
        : { text: t('shell.tx.mode.passive'), cls: 'text-primary border-strong' };

  return (
    <div ref={rootRef} className="relative shrink-0">
      <button
        ref={btnRef}
        type="button"
        data-tour="topbar.txmode"
        onClick={() => (open ? close() : setOpen(true))}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-controls={open ? popId : undefined}
        style={{ backgroundColor: tone.bg, borderColor: tone.border, color: tone.color }}
        className="h-[32px] min-w-[150px] px-2.5 border flex items-center justify-center gap-1.5 text-[12px] font-bold font-mono tabular-nums cursor-pointer rounded-[3px] whitespace-nowrap"
        title={t('shell.tx.tooltip')}
      >
        {kind === 'active' || kind === 'locked' ? (
          <ShieldAlert className="w-4 h-4" aria-hidden="true" />
        ) : (
          <ShieldCheck className="w-4 h-4" aria-hidden="true" />
        )}
        <span>{label}</span>
      </button>

      {open && (
        <div
          id={popId}
          role="dialog"
          aria-label={t('shell.tx.title')}
          style={{ backgroundColor: 'var(--bg-panel)', borderColor: 'var(--border-strong)' }}
          className="absolute right-0 top-[36px] z-50 w-[400px] border rounded-[3px] shadow-lg p-2.5 text-[12px] text-[var(--text-primary)]"
        >
          <div className="flex items-center justify-between mb-2">
            <span className="font-bold uppercase tracking-wide text-[11px] text-[var(--text-secondary)]">
              {t('shell.tx.title')}
            </span>
            {armedCount > 0 && (
              <button
                type="button"
                onClick={() => void onDisarmAll()}
                className="h-[24px] px-2 border border-warn text-warn text-[11px] font-bold cursor-pointer rounded-[3px]"
              >
                {t('shell.tx.disarmAll')}
              </button>
            )}
          </div>

          {latched && (
            <div className="mb-2 flex items-center gap-2 px-2 py-1.5 border border-[var(--status-critical-border)] bg-[var(--status-critical-bg)] text-critical text-[11.5px]">
              <span className="font-mono tabular-nums font-bold">{t('sec.tx.panicLatched')}</span>
              <span className="flex-1">{t('sec.tx.clearLatchFirst')}</span>
              <button
                type="button"
                onClick={() => void onClearPanic()}
                className="h-[24px] px-2 border border-critical text-critical text-[11px] font-bold cursor-pointer rounded-[3px]"
              >
                {t('sec.tx.clearPanic')}
              </button>
            </div>
          )}

          {total === 0 ? (
            <div className="flex flex-col gap-2">
              <div className="text-[var(--text-secondary)]">{t('shell.tx.noBusHint')}</div>
              <button
                type="button"
                autoFocus
                onClick={() => {
                  databaseStore.setActiveDocTab('connections');
                  close();
                }}
                className="h-[26px] px-2 self-start border border-[var(--border-strong)] text-[11.5px] cursor-pointer rounded-[3px]"
              >
                {t('shell.tx.openConnections')}
              </button>
            </div>
          ) : (
            <ul className="flex flex-col gap-1.5">
              {connected.map((b) => {
                const badge = modeBadge(b);
                const isPending = pending.has(b.busId);
                const confirming = confirmBus === b.busId && !b.txArmed;
                return (
                  <li
                    key={b.busId}
                    className="border border-[var(--border-strong)] rounded-[3px] p-2 flex flex-col gap-1.5"
                  >
                    <div className="flex items-center gap-2">
                      <span
                        title={busLabel(b)}
                        className="font-mono tabular-nums font-bold truncate flex-1 min-w-0"
                      >
                        {busLabel(b)}
                      </span>
                      {isPending ? (
                        <Loader2
                          className="w-4 h-4 animate-spin text-warn"
                          aria-label={t('shell.tx.pending')}
                        />
                      ) : b.txArmed ? (
                        <button
                          type="button"
                          onClick={() => void applyMode(b.busId, false)}
                          className="h-[24px] px-2 border border-[var(--status-nominal-border)] text-nominal text-[11px] font-bold cursor-pointer rounded-[3px]"
                        >
                          {t('shell.tx.disarm')}
                        </button>
                      ) : (
                        !confirming && (
                          <button
                            type="button"
                            onClick={() => setConfirmBus(b.busId)}
                            disabled={latched || armBlock(b) !== null}
                            title={
                              latched
                                ? t('sec.tx.clearLatchFirst')
                                : armBlock(b) === 'hw'
                                  ? t('conn.remote.armNeedsHw')
                                  : armBlock(b) === 'sw'
                                    ? t('conn.remote.armNeedsSw')
                                    : undefined
                            }
                            className="h-[24px] px-2 border border-warn text-warn text-[11px] font-bold cursor-pointer rounded-[3px] disabled:cursor-not-allowed disabled:opacity-40"
                          >
                            {t('shell.tx.arm')}
                          </button>
                        )
                      )}
                    </div>
                    <div className="flex items-center gap-1.5 flex-wrap">
                      <span
                        className={`px-1.5 border text-[10.5px] font-bold font-mono tabular-nums whitespace-nowrap shrink-0 ${badge.cls}`}
                      >
                        {badge.text}
                      </span>
                      {isRemoteDirectBus(b.deviceId) && (
                        <span
                          className={`px-1.5 border text-[10.5px] font-bold font-mono tabular-nums whitespace-nowrap shrink-0 ${
                            b.txArmed
                              ? 'bg-warn text-on-accent border-warn'
                              : 'text-primary border-strong'
                          }`}
                        >
                          {t(b.txArmed ? 'conn.remote.sw.active' : 'conn.remote.sw.disarmed')}
                        </span>
                      )}
                      <EnforcementBadge kind={b.listenOnlyEnforcement ?? null} />
                      <span className="font-mono tabular-nums text-[10.5px] text-[var(--text-secondary)] ml-auto whitespace-nowrap">
                        {b.busState}
                      </span>
                    </div>
                    {confirming && !isPending && (
                      <div className="border border-[var(--status-warn-border)] bg-[var(--status-warn-bg)] p-2 flex flex-col gap-1.5">
                        <div className="text-warn text-[11.5px]">
                          {t('shell.tx.confirmText', { bus: b.busId + 1 })}
                        </div>
                        <div className="flex gap-1.5">
                          <button
                            type="button"
                            autoFocus
                            disabled={latched}
                            onClick={() => void applyMode(b.busId, true)}
                            className="h-[24px] px-2 bg-warn text-on-accent text-[11px] font-bold cursor-pointer rounded-[3px]"
                          >
                            {t('shell.tx.confirm', { bus: b.busId + 1 })}
                          </button>
                          <button
                            type="button"
                            onClick={() => setConfirmBus(null)}
                            className="h-[24px] px-2 border border-[var(--border-strong)] text-[11px] cursor-pointer rounded-[3px]"
                          >
                            {t('shell.tx.cancel')}
                          </button>
                        </div>
                      </div>
                    )}
                    {errors[b.busId] !== undefined && (
                      <div
                        role="alert"
                        className={`${errors[b.busId] === t('sec.tx.inFlightDisarmed') ? 'text-warn' : 'text-critical'} text-[11px] font-mono tabular-nums break-words`}
                      >
                        {errors[b.busId] === t('sec.tx.inFlightDisarmed')
                          ? errors[b.busId]
                          : t('shell.tx.error', { err: errors[b.busId] })}
                      </div>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      )}
    </div>
  );
};
