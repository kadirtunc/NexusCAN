'use client';

import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Lock, Minus, Plus, RotateCcw, ShieldAlert, Zap } from 'lucide-react';
import { useI18n } from '../../i18n';
import { diagnosticsStore, useDiagnosticsSelector } from '../../store/diagnosticsStore';
import { telemetryStore, useTelemetryHeader } from '../../store/telemetryStore';
import { PID_CATALOG, type PidDefinition } from '../../types/diagnostics';
import type {
  DatabaseSchemaDto,
  SignalSchemaDto,
} from '../../types/netdb';
import type {
  SimulationLedOperator,
  SimulationSignalBindingDto,
  SimulationValueScaleDto,
  SimulationWidgetDto,
  SimulationWidgetKind,
} from '../../types/simulation';
import { SimulationGraphCanvas } from './SimulationGraphCanvas';
import { SimulationMapWidget } from './SimulationMapWidget';
import {
  formatButtonModeShortTag,
  formatHotkeyBadge,
  formatStepDeltaBadge,
  resolveEffectiveCycleOptions,
} from './buttonControlUtils';
import {
  type SimulationRuntimeBus,
  useRuntimeBytesValue,
  useRuntimeMessageBytes,
  useRuntimePeakValue,
  useRuntimeSignalValue,
} from './simulationRuntimeBus';
import {
  TextboxWidgetView,
  type TextboxAdapter,
  type TextboxSendOutcome,
} from './TextboxWidgetView';
import {
  decodeAscii,
  formatHexBytes,
  parseDecimalNumber,
  parseHexInteger,
} from './textboxCodec';
import {
  ACCENT_HEX_MAP,
  DEFAULT_GEAR_MAP,
  enumTableToComboOptions,
  makeSignalBusKey,
  physicalToRawIntAndHex,
  resolveSignalZone,
  zoneColorCss,
} from './virtualCanPacking';

export type SimulationTelemetrySource = 'virtual' | 'live_bridge';

const EMPTY_GROUP_QUICK_KINDS: ReadonlyArray<{
  kind: SimulationWidgetKind;
  label: string;
}> = [
  { kind: 'button', label: '+ BTN' },
  { kind: 'checkbox', label: '+ CHK' },
  { kind: 'combobox', label: '+ CMB' },
  { kind: 'slider', label: '+ SLD' },
  { kind: 'knob', label: '+ POT' },
  { kind: 'gauge', label: '+ GAUGE' },
  { kind: 'numeric', label: '+ NUM' },
];

export interface SimulationWidgetBodyProps {
  widget: SimulationWidgetDto;
  runtimeBus: SimulationRuntimeBus;
  isRunMode: boolean;
  telemetrySource: SimulationTelemetrySource;
  activeSchema: DatabaseSchemaDto | null;
  allBindings: readonly SimulationSignalBindingDto[];
  isLiveBusArmed?: boolean;
  onLiveTransmitSignal?: (binding: SimulationSignalBindingDto, value: number, txCycleMs?: number) => void;
  /**
   * Replaces the default stimulus path (runtimeBus.writeStimulus + CAN live transmit) for
   * non-CAN data sources such as UDS WriteDataByIdentifier. The handler owns gating, clamping
   * and any echo back to the runtime bus.
   */
  onStimulus?: (
    binding: SimulationSignalBindingDto,
    value: number,
    flags?: { holdMomentary?: boolean; releaseMomentary?: boolean }
  ) => void;
  /** Replaces the default numeric textbox send path (e.g. UDS ascii / hex-bytes writes). */
  textboxAdapter?: TextboxAdapter;
  canMutate?: boolean;
  groupChildCount?: number;
  onQuickAddToGroup?: (groupId: string, kind: SimulationWidgetKind) => void;
}

function polarPoint(cx: number, cy: number, r: number, angleDegFromTop: number): { x: number; y: number } {
  const rad = (angleDegFromTop * Math.PI) / 180;
  return {
    x: cx + r * Math.sin(rad),
    y: cy - r * Math.cos(rad),
  };
}

function describeArc(
  cx: number,
  cy: number,
  r: number,
  startAngleDeg: number,
  endAngleDeg: number
): string {
  const clampedStart = Math.max(-120, Math.min(120, startAngleDeg));
  const clampedEnd = Math.max(-120, Math.min(120, endAngleDeg));
  if (clampedEnd - clampedStart <= 0.15) {
    return '';
  }
  const pStart = polarPoint(cx, cy, r, clampedStart);
  const pEnd = polarPoint(cx, cy, r, clampedEnd);
  const largeArc = clampedEnd - clampedStart > 180 ? 1 : 0;
  return `M ${pStart.x.toFixed(2)} ${pStart.y.toFixed(2)} A ${r} ${r} 0 ${largeArc} 1 ${pEnd.x.toFixed(2)} ${pEnd.y.toFixed(2)}`;
}

function evaluateLedOperator(
  value: number,
  op: SimulationLedOperator,
  threshold: number
): boolean {
  switch (op) {
    case 'eq':
      return Math.abs(value - threshold) < 1e-5;
    case 'neq':
      return Math.abs(value - threshold) >= 1e-5;
    case 'gt':
      return value > threshold;
    case 'gte':
      return value >= threshold;
    case 'lt':
      return value < threshold;
    case 'lte':
      return value <= threshold;
  }
}

function formatLedOpSymbol(op: SimulationLedOperator): string {
  switch (op) {
    case 'eq':
      return '==';
    case 'neq':
      return '!=';
    case 'gt':
      return '>';
    case 'gte':
      return '>=';
    case 'lt':
      return '<';
    case 'lte':
      return '<=';
  }
}

function findBoundSchemaSignal(
  binding: SimulationSignalBindingDto | null,
  schema: DatabaseSchemaDto | null
): SignalSchemaDto | null {
  if (!binding || !schema) return null;
  return (
    schema.signals.find(
      (s) =>
        s.messageKey === binding.messageKey && s.name === binding.signalName
    ) ??
    schema.signals.find((s) => s.name === binding.signalName) ??
    null
  );
}

function ReadOnlyCloudLockStrip({ isListenOnly = true }: { isListenOnly?: boolean } = {}): React.JSX.Element {
  const { t } = useI18n();
  return (
    <div
      className="inline-flex items-center gap-1 rounded-[2px] border px-1.5 py-0.5 font-mono text-[9px] font-semibold uppercase tracking-wider"
      style={{
        backgroundColor: 'var(--status-nominal-bg)',
        borderColor: 'var(--status-nominal-border)',
        color: 'var(--status-nominal)',
      }}
      title={isListenOnly ? t('simWdg.lock.listenOnlyTitle') : t('simWdg.lock.cloudReadOnlyTitle')}
    >
      <Lock className="h-2.5 w-2.5 shrink-0" aria-hidden="true" />
      <span>{isListenOnly ? t('simWdg.lock.listenOnlyTag') : t('simWdg.lock.cloudReadOnlyTag')}</span>
    </div>
  );
}

function cockpitTrackY(x: number): number {
  return 27 + Math.max(0, 82 - x) * 0.34;
}

function cockpitSegment(start: number, end: number): string {
  const startY = cockpitTrackY(start);
  const endY = cockpitTrackY(end);
  return `${start + 4},${startY} ${end + 4},${endY} ${end},${endY + 15} ${start},${startY + 15}`;
}

function CockpitGaugeView({
  widget, value, min, span, scale, formatted, unit, status, activeColor,
}: {
  widget: SimulationWidgetDto;
  value: number | null;
  min: number;
  span: number;
  scale: SimulationValueScaleDto;
  formatted: string;
  unit: string;
  status: string;
  activeColor: string;
}): React.JSX.Element {
  const trackStart = 22;
  const trackWidth = 276;
  const segmentCount = 20;
  const segmentWidth = trackWidth / segmentCount;
  const tickCount = Math.max(2, Math.min(16, widget.config.majorTicks ?? 6));
  const toX = (n: number) => trackStart + trackWidth * Math.max(0, Math.min(1, (n - min) / span));
  const valueX = toX(value ?? min);
  const zeroX = toX(0);
  const signed = min < 0 && min + span > 0;
  const fillStart = signed ? Math.min(zeroX, valueX) : trackStart;
  const fillEnd = signed ? Math.max(zeroX, valueX) : valueX;
  const labelStride = Math.max(1, Math.ceil(tickCount / 5));

  return (
    <svg
      viewBox="0 0 320 122"
      className="h-full w-full select-none font-mono tabular-nums"
      role="img"
      aria-label={`${widget.title}: ${formatted} ${unit}`}
    >
      <path d="M8 9H294L312 27V101L295 115H25L8 98Z" fill="var(--bg-canvas)" stroke="var(--border-hairline)" />
      <path d="M13 91V55L62 17H282" fill="none" stroke="var(--border-strong)" />
      {Array.from({ length: segmentCount }, (_, index) => {
        const start = trackStart + index * segmentWidth;
        const end = start + segmentWidth - (index === segmentCount - 1 ? 0 : 2);
        const activeStart = Math.max(start, fillStart);
        const activeEnd = Math.min(end, fillEnd);
        const zone = resolveSignalZone(min + ((start + end) / 2 - trackStart) * span / trackWidth, scale);
        const color = zoneColorCss(zone, widget.accentColor);
        return (
          <g key={index}>
            <polygon
              points={cockpitSegment(start, end)}
              fill={zone === 'nominal' ? 'var(--border-strong)' : color}
              opacity={zone === 'nominal' ? 1 : 0.42}
            />
            {value !== null && activeStart < activeEnd && (
              <polygon points={cockpitSegment(activeStart, activeEnd)} fill={color} />
            )}
          </g>
        );
      })}
      {Array.from({ length: tickCount + 1 }, (_, index) => {
        const fraction = index / tickCount;
        const x = trackStart + trackWidth * fraction;
        const y = cockpitTrackY(x) + 19;
        const tickValue = min + span * fraction;
        const edge = index === 0 || index === tickCount;
        const label = span >= 20 ? Math.round(tickValue).toString() : Number(tickValue.toPrecision(3)).toString();
        return (
          <g key={index} fill="var(--text-muted)">
            <path d={`M${x} ${y}v4`} stroke="var(--border-strong)" />
            {(edge || (index % labelStride === 0 && (!signed || Math.abs(x - zeroX) > 22))) && (
              <text x={x} y={y + 14} textAnchor={index === 0 ? 'start' : index === tickCount ? 'end' : 'middle'} fontSize="10">{label}</text>
            )}
          </g>
        );
      })}
      {signed && (
        <g fill="var(--text-ink)">
          <path d={`M${zeroX} ${cockpitTrackY(zeroX) + 17}v6`} stroke="var(--text-ink)" />
          {zeroX - trackStart > 18 && trackStart + trackWidth - zeroX > 18 && (
            <text x={zeroX} y={cockpitTrackY(zeroX) + 33} textAnchor="middle" fontSize="10">0</text>
          )}
        </g>
      )}
      {(widget.config.showNeedle ?? true) && value !== null && (
        <path
          d={`M${valueX - 5} ${cockpitTrackY(valueX) - 10}h10l-5 7Z`}
          fill={activeColor}
        />
      )}
      {(widget.config.showDigital ?? true) && (
        <>
          <text x="145" y="103" textAnchor="middle" fill="var(--text-ink)" fontSize={Math.min(38, 280 / Math.max(1, formatted.length))} fontWeight="700">{formatted}</text>
          <text x="292" y="90" textAnchor="end" fill="var(--text-muted)" fontSize="11">{unit}</text>
          <text x="292" y="103" textAnchor="end" fill={value === null ? 'var(--text-muted)' : activeColor} fontSize="9">{status}</text>
        </>
      )}
    </svg>
  );
}

interface GaugeDisplayProps {
  label: string;
  formatted: string;
  unit: string;
  status: string;
  activeColor: string;
  value: number | null;
  min: number;
  max: number;
  position: number;
  origin: number;
  majorTicks: number;
  showMarker: boolean;
  showDigital: boolean;
}

function SemicircleGaugeView({
  label, formatted, unit, status, activeColor, value, min, max, position,
  origin, majorTicks, showMarker, showDigital,
}: GaugeDisplayProps): React.JSX.Element {
  const cx = 120;
  const cy = 109;
  const radius = 85;
  const startAngle = origin * 180 - 90;
  const valueAngle = position * 180 - 90;
  const marker = polarPoint(cx, cy, radius, valueAngle);
  const signed = min < 0 && max > 0;
  const zero = polarPoint(cx, cy, radius - 13, startAngle);

  return (
    <svg viewBox="0 0 240 142" className="h-full w-full select-none font-mono tabular-nums" role="img" aria-label={label}>
      <path
        d={describeArc(cx, cy, radius, -90, 90)}
        fill="none"
        stroke="var(--border-strong)"
        strokeWidth="14"
        strokeLinecap="round"
      />
      {value !== null && startAngle !== valueAngle && (
        <path
          d={describeArc(cx, cy, radius, Math.min(startAngle, valueAngle), Math.max(startAngle, valueAngle))}
          fill="none"
          stroke={activeColor}
          strokeWidth="14"
          strokeLinecap="round"
        />
      )}
      {Array.from({ length: majorTicks + 1 }, (_, index) => {
        const angle = index * 180 / majorTicks - 90;
        const inner = polarPoint(cx, cy, radius + 11, angle);
        const outer = polarPoint(cx, cy, radius + 16, angle);
        return <line key={index} x1={inner.x} y1={inner.y} x2={outer.x} y2={outer.y} stroke="var(--text-muted)" />;
      })}
      {signed && <circle cx={zero.x} cy={zero.y} r="2" fill="var(--text-muted)" />}
      {showMarker && value !== null && (
        <circle cx={marker.x} cy={marker.y} r="5" fill="var(--text-ink)" stroke="var(--bg-canvas)" strokeWidth="2" />
      )}
      {showDigital && (
        <>
          <text x={cx} y="88" textAnchor="middle" fill="var(--text-ink)" fontSize={Math.min(34, 198 / formatted.length)} fontWeight="700">{formatted}</text>
          <text x={cx} y="105" textAnchor="middle" fill="var(--text-muted)" fontSize="11">{unit}</text>
          <text x={cx} y="128" textAnchor="middle" fill={value === null ? 'var(--text-muted)' : activeColor} fontSize="10">{status}</text>
        </>
      )}
      <text x="35" y="130" textAnchor="middle" fill="var(--text-muted)" fontSize="10">{Number(min.toPrecision(5))}</text>
      <text x="205" y="130" textAnchor="middle" fill="var(--text-muted)" fontSize="10">{Number(max.toPrecision(5))}</text>
    </svg>
  );
}

function HudGaugeView({
  label, formatted, unit, status, activeColor, value, min, max, position,
  origin, majorTicks, showMarker, showDigital,
}: GaugeDisplayProps): React.JSX.Element {
  const scaleStart = 23;
  const scaleWidth = 254;
  const valueX = scaleStart + position * scaleWidth;
  const originX = scaleStart + origin * scaleWidth;

  return (
    <svg viewBox="0 0 300 144" className="h-full w-full select-none font-mono tabular-nums" role="img" aria-label={label}>
      <rect x="12" y="9" width="276" height="124" rx="3" fill="var(--bg-canvas)" stroke="var(--border-hairline)" />
      <path d="M12 30V9h21M267 9h21v21" fill="none" stroke={value === null ? 'var(--border-strong)' : activeColor} strokeWidth="2" />
      {showDigital && (
        <>
          <text x="23" y="72" fill="var(--text-ink)" fontSize={Math.min(62, 300 / formatted.length)} fontWeight="700">{formatted}</text>
          <text x="277" y="31" textAnchor="end" fill={value === null ? 'var(--text-muted)' : activeColor} fontSize="10">{status}</text>
          <text x="277" y="72" textAnchor="end" fill="var(--text-muted)" fontSize="12">{unit}</text>
        </>
      )}
      <rect x={scaleStart} y="96" width={scaleWidth} height="3" fill="var(--border-strong)" />
      {value !== null && (
        <rect x={Math.min(valueX, originX)} y="96" width={Math.abs(valueX - originX)} height="3" fill={activeColor} />
      )}
      {Array.from({ length: majorTicks + 1 }, (_, index) => {
        const x = scaleStart + index * scaleWidth / majorTicks;
        return <path key={index} d={`M${x} 101v4`} stroke="var(--border-strong)" />;
      })}
      {min < 0 && max > 0 && <path d={`M${originX} 101v7`} stroke="var(--text-muted)" />}
      {showMarker && value !== null && <path d={`M${valueX - 4} 87h8l-4 7Z`} fill={activeColor} />}
      <text x={scaleStart} y="121" fill="var(--text-muted)" fontSize="11">{Number(min.toPrecision(5))}</text>
      <text x={scaleStart + scaleWidth} y="121" textAnchor="end" fill="var(--text-muted)" fontSize="11">{Number(max.toPrecision(5))}</text>
    </svg>
  );
}

function GaugeWidgetView({
  widget,
  value,
  pid,
}: {
  widget: SimulationWidgetDto;
  value: number | null;
  pid?: PidDefinition;
}): React.JSX.Element {
  const { t } = useI18n();
  const scale = pid ? widget.config.gaugeObdScale ?? {} : widget.config;
  const min = scale.min ?? (pid ? pid.min : widget.binding?.min ?? 0);
  const max = scale.max ?? (pid ? pid.max : widget.binding?.max ?? 100);
  const safeSpan = Math.max(1e-6, max - min);
  const majorTicks = Math.max(2, Math.min(16, widget.config.majorTicks ?? 6));
  const showNeedle = widget.config.showNeedle ?? true;
  const showDigital = widget.config.showDigital ?? true;
  const decimals = widget.binding?.decimals ?? 1;
  const unit = pid?.unit ?? widget.binding?.unit ?? '';
  const formatted = value === null ? '—' : pid ? pid.formatValue(value) : value.toFixed(decimals);

  const zone = resolveSignalZone(value ?? min, scale);
  const activeColor = zoneColorCss(zone, widget.accentColor);

  const status = value === null ? '—' : zone === 'critical'
    ? t('simWdg.status.crit')
    : zone === 'warning' ? t('simWdg.status.warn') : t('simWdg.status.nom');

  if (widget.config.gaugeAppearance === 'cockpit') {
    return (
      <CockpitGaugeView
        widget={widget}
        value={value}
        min={min}
        span={safeSpan}
        scale={scale}
        formatted={formatted}
        unit={unit}
        status={status}
        activeColor={activeColor}
      />
    );
  }

  const norm = Math.max(0, Math.min(1, ((value ?? min) - min) / safeSpan));
  if (widget.config.gaugeAppearance === 'semicircle' || widget.config.gaugeAppearance === 'hud') {
    const Display = widget.config.gaugeAppearance === 'semicircle' ? SemicircleGaugeView : HudGaugeView;
    return (
      <Display
        label={`${widget.title}: ${formatted} ${unit}`}
        formatted={formatted}
        unit={unit}
        status={status}
        activeColor={activeColor}
        value={value}
        min={min}
        max={max}
        position={norm}
        origin={min < 0 && max > 0 ? -min / safeSpan : 0}
        majorTicks={majorTicks}
        showMarker={showNeedle}
        showDigital={showDigital}
      />
    );
  }

  const valueAngle = -120 + norm * 240;
  const cx = 110;
  const cy = 104;
  const rTrack = 70;
  const rZone = 78;

  const valToAngle = (v: number) =>
    -120 + Math.max(0, Math.min(1, (v - min) / safeSpan)) * 240;

  const needleTip = polarPoint(cx, cy, rTrack - 8, valueAngle);
  const needleTail = polarPoint(cx, cy, 12, valueAngle + 180);

  return (
    <div className="flex h-full w-full min-h-0 flex-col items-center justify-center p-1.5">
      <svg
        viewBox="0 0 220 168"
        className="h-full w-full max-h-[220px] select-none font-mono tabular-nums"
        role="img"
        aria-label={`${widget.title}: ${formatted} ${unit}`}
      >
        {/* Threshold zone outer segments */}
        {typeof scale.critLow === 'number' &&
          scale.critLow > min && (
            <path
              d={describeArc(cx, cy, rZone, -120, valToAngle(scale.critLow))}
              fill="none"
              stroke="var(--status-critical)"
              strokeWidth="3"
            />
          )}
        {typeof scale.warnLow === 'number' &&
          scale.warnLow > (scale.critLow ?? min) && (
            <path
              d={describeArc(
                cx,
                cy,
                rZone,
                valToAngle(scale.critLow ?? min),
                valToAngle(scale.warnLow)
              )}
              fill="none"
              stroke="var(--status-warn)"
              strokeWidth="3"
            />
          )}
        {typeof scale.warnHigh === 'number' &&
          scale.warnHigh < (scale.critHigh ?? max) && (
            <path
              d={describeArc(
                cx,
                cy,
                rZone,
                valToAngle(scale.warnHigh),
                valToAngle(scale.critHigh ?? max)
              )}
              fill="none"
              stroke="var(--status-warn)"
              strokeWidth="3"
            />
          )}
        {typeof scale.critHigh === 'number' &&
          scale.critHigh < max && (
            <path
              d={describeArc(cx, cy, rZone, valToAngle(scale.critHigh), 120)}
              fill="none"
              stroke="var(--status-critical)"
              strokeWidth="3"
            />
          )}

        {/* Base 240° dial track */}
        <path
          d={describeArc(cx, cy, rTrack, -120, 120)}
          fill="none"
          stroke="var(--border-strong)"
          strokeWidth="7"
        />

        {/* Active value arc */}
        {value !== null && norm > 0.002 && (
          <path
            d={describeArc(cx, cy, rTrack, -120, valueAngle)}
            fill="none"
            stroke={activeColor}
            strokeWidth="7"
          />
        )}

        {/* Major & minor ticks + numeric scale labels */}
        {Array.from({ length: majorTicks + 1 }).map((_, idx) => {
          const frac = idx / majorTicks;
          const ang = -120 + frac * 240;
          const pOuter = polarPoint(cx, cy, rTrack - 5, ang);
          const pInner = polarPoint(cx, cy, rTrack - 13, ang);
          const pLabel = polarPoint(cx, cy, rTrack - 24, ang);
          const tickVal = min + frac * safeSpan;
          const labelTxt =
            Math.abs(safeSpan) >= 20
              ? `${Math.round(tickVal)}`
              : tickVal.toFixed(1);

          return (
            <g key={idx}>
              <line
                x1={pOuter.x}
                y1={pOuter.y}
                x2={pInner.x}
                y2={pInner.y}
                stroke="var(--text-muted)"
                strokeWidth="1.4"
              />
              {(idx === 0 ||
                idx === majorTicks ||
                majorTicks <= 8 ||
                idx % 2 === 0) && (
                <text
                  x={pLabel.x}
                  y={pLabel.y + 3}
                  textAnchor="middle"
                  fill="var(--text-muted)"
                  fontSize="8.5"
                  fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
                >
                  {labelTxt}
                </text>
              )}
              {/* Sub-ticks */}
              {idx < majorTicks &&
                [1, 2, 3].map((sub) => {
                  const subFrac = (idx + sub / 4) / majorTicks;
                  const subAng = -120 + subFrac * 240;
                  const sO = polarPoint(cx, cy, rTrack - 5, subAng);
                  const sI = polarPoint(cx, cy, rTrack - 9, subAng);
                  return (
                    <line
                      key={sub}
                      x1={sO.x}
                      y1={sO.y}
                      x2={sI.x}
                      y2={sI.y}
                      stroke="var(--border-strong)"
                      strokeWidth="1"
                    />
                  );
                })}
            </g>
          );
        })}

        {/* Precision needle */}
        {showNeedle && value !== null && (
          <g>
            <line
              x1={needleTail.x}
              y1={needleTail.y}
              x2={needleTip.x}
              y2={needleTip.y}
              stroke={activeColor}
              strokeWidth="2.2"
            />
            <rect
              x={cx - 4.5}
              y={cy - 4.5}
              width="9"
              height="9"
              fill="var(--bg-elevated)"
              stroke="var(--text-ink)"
              strokeWidth="1.5"
            />
          </g>
        )}

        {/* Digital center-bottom readout */}
        {showDigital && (
          <g>
            <rect
              x="54"
              y="124"
              width="112"
              height="34"
              fill="var(--bg-canvas)"
              stroke="var(--border-hairline)"
              strokeWidth="1"
            />
            <text
              x={cx}
              y="142"
              textAnchor="middle"
              fill="var(--text-ink)"
              fontSize="14"
              fontWeight="700"
              fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
            >
              {formatted}
            </text>
            <text
              x={cx}
              y="153"
              textAnchor="middle"
              fill={zone === 'nominal' ? 'var(--text-muted)' : activeColor}
              fontSize="8.5"
              fontFamily="ui-monospace, SFMono-Regular, Menlo, monospace"
            >
              {unit ? `${unit} · ` : ''}
              {status}
            </text>
          </g>
        )}
      </svg>
    </div>
  );
}

function ObdGaugeWidgetView({
  widget,
  pid,
  canRead,
}: {
  widget: SimulationWidgetDto;
  pid: PidDefinition;
  canRead: boolean;
}): React.JSX.Element {
  const { t } = useI18n();
  const config = useDiagnosticsSelector((state) => state.session.config);
  const connected = useDiagnosticsSelector((state) => state.session.connected);
  const activeTabId = useDiagnosticsSelector((state) => state.activeTabId);
  const mockMode = useDiagnosticsSelector((state) => state.mockMode);
  const { buses, txPanicLatched } = useTelemetryHeader();
  const [reading, setReading] = useState(false);
  const [result, setResult] = useState<{ value: number | null } | null>(null);
  const pending = useRef<symbol | null>(null);
  const canRequest =
    canRead && connected && !mockMode && !txPanicLatched &&
    buses.some((bus) => bus.busId === config.busId && bus.connected && !bus.listenOnly && bus.txArmed);

  useEffect(() => {
    setResult(null);
    setReading(false);
    return () => {
      pending.current = null;
    };
  }, [activeTabId, config, canRequest]);

  async function readPid(): Promise<void> {
    const state = diagnosticsStore.getState();
    const header = telemetryStore.getHeaderSlice();
    if (pending.current || !canRequest || state.activeTabId !== activeTabId ||
        state.session.config !== config || !state.session.connected || state.mockMode || header.txPanicLatched ||
        !header.buses.some((bus) => bus.busId === state.session.config.busId && bus.connected && !bus.listenOnly && bus.txArmed)) return;
    const request = Symbol();
    pending.current = request;
    setReading(true);
    setResult(null);
    try {
      const exchange = await diagnosticsStore.sendUds(0x01, null, [pid.pid], 'physical', 'panel');
      const response = exchange?.response;
      const raw = response?.raw;
      const value = response?.positive && raw && raw[0] === 0x41 && raw[1] === pid.pid && raw.length >= 2 + pid.bytes
        ? pid.formula(raw.slice(2, 2 + pid.bytes))
        : null;
      if (pending.current === request) {
        setResult({ value: value !== null && Number.isFinite(value) ? value : null });
      }
    } catch {
      if (pending.current === request) setResult({ value: null });
    } finally {
      if (pending.current === request) {
        pending.current = null;
        setReading(false);
      }
    }
  }

  const sample = canRequest ? result : null;
  return (
    <div className="flex h-full min-h-0 flex-col items-center">
      <div className="w-full min-h-0 flex-1">
        <GaugeWidgetView widget={widget} value={sample?.value ?? null} pid={pid} />
      </div>
      <div className="flex flex-wrap items-center justify-center gap-x-2 px-1 pb-1 text-center text-xs text-muted">
        {canRead && (
          <button
            type="button"
            disabled={!canRequest || reading}
            onClick={() => void readPid()}
            className="rounded border border-hairline bg-surface px-2 py-0.5 text-ink disabled:opacity-50"
          >
            {t('simWdg.obd.read')}
          </button>
        )}
        <span role="status" className={!canRead ? 'font-mono tabular-nums' : undefined}>
          {reading ? t('simWdg.obd.reading')
            : !canRead ? `OBD-II · 0x${pid.pid.toString(16).toUpperCase().padStart(2, '0')}`
            : !canRequest ? t('simWdg.obd.arm')
            : sample?.value === null ? t('simWdg.obd.failed')
            : sample ? t('simWdg.obd.sample') : t('simWdg.obd.waiting')}
        </span>
      </div>
    </div>
  );
}

function BarWidgetView({
  widget,
  value,
  peakValue,
  onResetPeak,
}: {
  widget: SimulationWidgetDto;
  value: number;
  peakValue: number;
  onResetPeak: () => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const min = widget.config.min ?? widget.binding?.min ?? 0;
  const max = widget.config.max ?? widget.binding?.max ?? 100;
  const safeSpan = Math.max(1e-6, max - min);
  const norm = Math.max(0, Math.min(1, (value - min) / safeSpan));
  const peakNorm = Math.max(0, Math.min(1, (peakValue - min) / safeSpan));
  const vertical = widget.config.orientation === 'vertical';
  const showPeak = widget.config.showPeakHold ?? false;
  const majorTicks = Math.max(2, Math.min(12, widget.config.majorTicks ?? 5));
  const decimals = widget.binding?.decimals ?? 1;
  const unit = widget.binding?.unit ?? '';

  const zone = resolveSignalZone(value, widget.config);
  const fillColor = zoneColorCss(zone, widget.accentColor);

  if (vertical) {
    return (
      <div className="flex h-full w-full min-h-0 items-stretch justify-between gap-2.5 p-2.5">
        <div className="flex flex-col justify-between font-mono text-[9px] tabular-nums text-muted">
          {Array.from({ length: majorTicks + 1 }).map((_, i) => {
            const v = max - (i / majorTicks) * safeSpan;
            return (
              <span key={i}>
                {Math.abs(safeSpan) >= 20 ? Math.round(v) : v.toFixed(1)}
              </span>
            );
          })}
        </div>

        <div className="relative w-8 shrink-0 border border-hairline bg-canvas">
          <div
            className="absolute right-0 bottom-0 left-0 transition-[height] duration-75"
            style={{
              height: `${(norm * 100).toFixed(2)}%`,
              backgroundColor: fillColor,
            }}
          />
          {showPeak && (
            <div
              className="absolute right-0 left-0 h-[2px]"
              style={{
                bottom: `${(peakNorm * 100).toFixed(2)}%`,
                backgroundColor: 'var(--text-ink)',
              }}
              title={t('simWdg.bar.peakTitle', { peak: peakValue.toFixed(decimals), unit })}
            />
          )}
        </div>

        <div className="flex min-w-0 flex-1 flex-col justify-between font-mono tabular-nums">
          <div>
            <div className="text-sm font-bold text-ink">
              {value.toFixed(decimals)}
            </div>
            <div className="text-[10px] text-muted">{unit || t('simWdg.common.raw')}</div>
          </div>
          {showPeak && (
            <button
              type="button"
              onClick={onResetPeak}
              className="inline-flex items-center gap-1 self-start rounded-[2px] border border-hairline bg-elevated px-1.5 py-0.5 text-[9px] text-muted hover:border-strong hover:text-ink"
              title={t('simWdg.bar.resetPeakTitle')}
            >
              <RotateCcw className="h-2.5 w-2.5" aria-hidden="true" />
              {t('simWdg.bar.pk')} {peakValue.toFixed(decimals)}
            </button>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between gap-1.5 p-2.5">
      <div className="flex items-baseline justify-between gap-2 font-mono tabular-nums">
        <div className="flex items-baseline gap-1.5">
          <span className="text-base font-bold text-ink">
            {value.toFixed(decimals)}
          </span>
          {unit && <span className="text-[11px] text-muted">{unit}</span>}
        </div>
        <div className="flex items-center gap-1.5">
          {showPeak && (
            <button
              type="button"
              onClick={onResetPeak}
              className="inline-flex cursor-pointer items-center gap-1 rounded-[2px] border border-hairline bg-elevated px-1.5 py-0.5 text-[9px] text-muted hover:border-strong hover:text-ink"
              title={t('simWdg.bar.resetPeakTitle')}
            >
              <RotateCcw className="h-2.5 w-2.5" aria-hidden="true" />
              {t('simWdg.bar.pkColon')} {peakValue.toFixed(decimals)}
            </button>
          )}
          <span
            className="rounded-[2px] border border-hairline bg-canvas px-1 py-0.5 text-[9px] uppercase"
            style={{
              color: zone === 'nominal' ? 'var(--text-muted)' : fillColor,
            }}
          >
            {zone === 'critical' ? t('simWdg.status.crit') : zone === 'warning' ? t('simWdg.status.warn') : t('simWdg.status.nom')}
          </span>
        </div>
      </div>

      {/* Segmented / Continuous Bar Track */}
      <div className="relative h-5 w-full border border-hairline bg-canvas">
        <div
          className="h-full transition-[width] duration-75"
          style={{
            width: `${(norm * 100).toFixed(2)}%`,
            backgroundColor: fillColor,
          }}
        />
        {/* Warning / Critical Hairline Markers */}
        {typeof widget.config.warnHigh === 'number' && (
          <div
            className="pointer-events-none absolute top-0 bottom-0 w-[1px]"
            style={{
              left: `${Math.max(0, Math.min(100, ((widget.config.warnHigh - min) / safeSpan) * 100)).toFixed(2)}%`,
              backgroundColor: 'var(--status-warn)',
            }}
          />
        )}
        {typeof widget.config.critHigh === 'number' && (
          <div
            className="pointer-events-none absolute top-0 bottom-0 w-[1px]"
            style={{
              left: `${Math.max(0, Math.min(100, ((widget.config.critHigh - min) / safeSpan) * 100)).toFixed(2)}%`,
              backgroundColor: 'var(--status-critical)',
            }}
          />
        )}
        {/* Peak-Hold Hairline */}
        {showPeak && (
          <div
            className="pointer-events-none absolute top-0 bottom-0 w-[2px]"
            style={{
              left: `calc(${(peakNorm * 100).toFixed(2)}% - 1px)`,
              backgroundColor: 'var(--text-ink)',
            }}
          />
        )}
      </div>

      {/* Scale Ticks */}
      <div className="flex items-center justify-between font-mono text-[9px] tabular-nums text-muted">
        {Array.from({ length: majorTicks + 1 }).map((_, idx) => {
          const tickVal = min + (idx / majorTicks) * safeSpan;
          return (
            <span key={idx}>
              {Math.abs(safeSpan) >= 20
                ? Math.round(tickVal)
                : tickVal.toFixed(1)}
            </span>
          );
        })}
      </div>
    </div>
  );
}

function NumericWidgetView({
  widget,
  value,
  schemaSig,
}: {
  widget: SimulationWidgetDto;
  value: number;
  schemaSig: SignalSchemaDto | null;
}): React.JSX.Element {
  const { t } = useI18n();
  const decimals = widget.binding?.decimals ?? 1;
  const unit = widget.binding?.unit ?? '';
  const min = widget.config.min ?? widget.binding?.min ?? 0;
  const max = widget.config.max ?? widget.binding?.max ?? 100;
  const fontSize = widget.config.fontSize ?? 'md';
  const showRawHex = widget.config.showRawHex ?? false;

  const clampedLow = value < min;
  const clampedHigh = value > max;
  const zone = resolveSignalZone(value, widget.config);
  const accentCss = zoneColorCss(zone, widget.accentColor);

  const rawInfo = useMemo(
    () => physicalToRawIntAndHex(value, widget.binding, schemaSig),
    [schemaSig, value, widget.binding]
  );

  const fontClass =
    fontSize === 'lg'
      ? 'text-[26px] leading-none'
      : fontSize === 'sm'
        ? 'text-[16px] leading-tight'
        : 'text-[21px] leading-none';

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between p-2.5 font-mono tabular-nums">
      <div className="flex items-baseline justify-between gap-2">
        <span
          className={`truncate font-bold tracking-tight ${fontClass}`}
          style={{
            color: zone === 'nominal' ? 'var(--text-ink)' : accentCss,
          }}
        >
          {value.toFixed(decimals)}
        </span>
        {unit && (
          <span className="shrink-0 rounded-[2px] border border-hairline bg-elevated px-1.5 py-0.5 text-[10px] font-semibold text-muted">
            {unit}
          </span>
        )}
      </div>

      <div className="flex flex-wrap items-center justify-between gap-1.5 border-t border-hairline pt-1.5 text-[10px]">
        {showRawHex ? (
          <span className="text-muted">
            {t('simWdg.numeric.rawLabel')} <strong className="text-ink">{rawInfo.rawInt}</strong> ·{' '}
            <strong className="text-focus">{rawInfo.hex}</strong>
          </span>
        ) : (
          <span className="text-subtle">
            [{min} .. {max}]
          </span>
        )}

        <span
          className="rounded-[2px] border border-hairline bg-canvas px-1 py-0.5 text-[9px] uppercase"
          style={{
            color:
              clampedLow || clampedHigh
                ? 'var(--status-warn)'
                : zone === 'nominal'
                  ? 'var(--text-subtle)'
                  : accentCss,
          }}
        >
          {clampedLow
            ? t('simWdg.status.lowClamp')
            : clampedHigh
              ? t('simWdg.status.highClamp')
              : zone === 'critical'
                ? t('simWdg.status.critical')
                : zone === 'warning'
                  ? t('simWdg.status.warning')
                  : t('simWdg.status.inRange')}
        </span>
      </div>
    </div>
  );
}

function LedWidgetView({
  widget,
  value,
}: {
  widget: SimulationWidgetDto;
  value: number;
}): React.JSX.Element {
  const { t } = useI18n();
  const op = widget.config.ledOperator ?? 'gte';
  const threshold = widget.config.ledThreshold ?? 1;
  const onLabel = widget.config.onLabel || t('simWdg.led.active');
  const offLabel = widget.config.offLabel || t('simWdg.led.idle');
  const decimals = widget.binding?.decimals ?? 0;
  const unit = widget.binding?.unit ?? '';

  const isLit = evaluateLedOperator(value, op, threshold);
  const litColor = ACCENT_HEX_MAP[widget.accentColor];

  return (
    <div className="flex h-full w-full min-h-0 items-center justify-between gap-3 p-2.5 font-mono tabular-nums">
      <div className="flex min-w-0 items-center gap-2.5">
        {/* Crisp square/machined annunciator lens (0–2px sharp geometry) */}
        <div
          className="flex h-7 w-7 shrink-0 items-center justify-center rounded-[2px] border"
          style={
            isLit
              ? {
                  backgroundColor: `${litColor}26`,
                  borderColor: litColor,
                }
              : {
                  backgroundColor: 'var(--bg-canvas)',
                  borderColor: 'var(--border-strong)',
                }
          }
          aria-hidden="true"
        >
          <span
            className="h-3.5 w-3.5 rounded-[1px]"
            style={{
              backgroundColor: isLit ? litColor : 'var(--border-hairline)',
            }}
          />
        </div>

        <div className="min-w-0">
          <div
            className="truncate text-xs font-bold uppercase tracking-wider"
            style={{ color: isLit ? litColor : 'var(--text-muted)' }}
          >
            {isLit ? onLabel : offLabel}
          </div>
          <div className="truncate text-[10px] text-subtle">
            {t('simWdg.led.cond', { op: formatLedOpSymbol(op), threshold })}
          </div>
        </div>
      </div>

      <div className="shrink-0 text-right">
        <div className="text-xs font-semibold text-ink">
          {value.toFixed(decimals)}
        </div>
        {unit && <div className="text-[9px] text-muted">{unit}</div>}
      </div>
    </div>
  );
}

function EnumBadgeWidgetView({
  widget,
  value,
  schemaSig,
}: {
  widget: SimulationWidgetDto;
  value: number;
  schemaSig: SignalSchemaDto | null;
}): React.JSX.Element {
  const { t } = useI18n();
  const intKey = Math.round(value);
  const mergedMap = useMemo<Record<string, string>>(() => {
    return {
      ...(schemaSig?.enumTable ?? {}),
      ...(widget.config.enumMap ?? {}),
    };
  }, [schemaSig?.enumTable, widget.config.enumMap]);

  const resolvedLabel = mergedMap[String(intKey)];
  const accentHex = ACCENT_HEX_MAP[widget.accentColor];
  const entries = Object.entries(mergedMap).slice(0, 4);

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between p-2.5 font-mono tabular-nums">
      <div
        className="flex items-center justify-between gap-2 rounded-[2px] border px-2.5 py-1.5"
        style={
          resolvedLabel
            ? {
                backgroundColor: `${accentHex}18`,
                borderColor: accentHex,
              }
            : {
                backgroundColor: 'var(--bg-canvas)',
                borderColor: 'var(--border-hairline)',
              }
        }
      >
        <span className="truncate text-xs font-bold uppercase tracking-wider text-ink">
          {resolvedLabel ? `${intKey} : ${resolvedLabel}` : t('simWdg.enum.raw', { val: intKey })}
        </span>
        <span className="shrink-0 text-[10px] text-muted">
          0x{(intKey >>> 0).toString(16).toUpperCase().padStart(2, '0')}
        </span>
      </div>

      {entries.length > 0 && (
        <div className="flex flex-wrap gap-1 pt-1 text-[9px]">
          {entries.map(([k, lbl]) => {
            const active = Number(k) === intKey;
            return (
              <span
                key={k}
                className={`rounded-[2px] border px-1 py-0.5 ${
                  active
                    ? 'border-strong bg-elevated font-semibold text-ink'
                    : 'border-hairline bg-canvas text-subtle'
                }`}
              >
                {k}:{lbl}
              </span>
            );
          })}
        </div>
      )}
    </div>
  );
}

function gearGlyphFontSize(label: string): number {
  const len = label.length;
  if (len <= 1) return 66;
  if (len === 2) return 50;
  if (len === 3) return 38;
  return 26;
}

function GearIndicatorWidgetView({
  widget,
  value,
  schemaSig,
}: {
  widget: SimulationWidgetDto;
  value: number;
  schemaSig: SignalSchemaDto | null;
}): React.JSX.Element {
  const intKey = Math.round(value);
  const gears = useMemo<ReadonlyArray<{ key: number; label: string }>>(() => {
    const merged: Record<string, string> = {
      ...(schemaSig?.enumTable ?? {}),
      ...(widget.config.enumMap ?? {}),
    };
    const source = Object.keys(merged).length > 0 ? merged : DEFAULT_GEAR_MAP;
    return Object.entries(source)
      .map(([k, label]) => ({ key: Number(k), label }))
      .filter((entry) => Number.isFinite(entry.key))
      .sort((a, b) => a.key - b.key);
  }, [schemaSig?.enumTable, widget.config.enumMap]);

  const active = gears.find((g) => g.key === intKey) ?? null;
  const accentHex = ACCENT_HEX_MAP[widget.accentColor];
  const glyph = active ? active.label : String(intKey);

  return (
    <div className="flex h-full w-full min-h-0 items-center gap-2.5 p-2.5 font-mono tabular-nums">
      <svg
        viewBox="0 0 100 100"
        className="h-full max-h-full min-h-0 shrink-0 aspect-square"
        role="img"
        aria-label={glyph}
      >
        <rect
          x="2"
          y="2"
          width="96"
          height="96"
          rx="3"
          style={{
            fill: active ? `${accentHex}1A` : 'var(--bg-canvas)',
            stroke: active ? accentHex : 'var(--border-strong)',
          }}
          strokeWidth="3"
        />
        <text
          x="50"
          y="52"
          textAnchor="middle"
          dominantBaseline="central"
          fontWeight="700"
          fontSize={gearGlyphFontSize(glyph)}
          style={{ fill: active ? accentHex : 'var(--text-muted)' }}
          fontFamily="inherit"
        >
          {glyph}
        </text>
      </svg>

      <div className="flex min-w-0 flex-1 flex-col justify-center gap-1.5">
        <div className="flex flex-wrap gap-1">
          {gears.map((g) => {
            const isActive = g.key === intKey;
            return (
              <span
                key={g.key}
                className={`inline-flex h-5 min-w-5 items-center justify-center rounded-[2px] border px-1 text-[10px] font-bold uppercase ${
                  isActive ? '' : 'border-hairline bg-canvas text-subtle'
                }`}
                style={
                  isActive
                    ? {
                        backgroundColor: `${accentHex}26`,
                        borderColor: accentHex,
                        color: accentHex,
                      }
                    : undefined
                }
              >
                {g.label}
              </span>
            );
          })}
        </div>
        <span className="text-[9px] text-muted">
          {intKey} · 0x{(intKey >>> 0).toString(16).toUpperCase().padStart(2, '0')}
        </span>
      </div>
    </div>
  );
}

const GUARD_AUTO_DISARM_MS = 4000;

function ButtonWidgetView({
  widget,
  runtimeBus,
  signalKey,
  value,
  canStimulate,
  isLiveBridgeReadOnly,
  onWrite,
}: {
  widget: SimulationWidgetDto;
  runtimeBus: SimulationRuntimeBus;
  signalKey: string | null;
  value: number;
  canStimulate: boolean;
  isLiveBridgeReadOnly: boolean;
  onWrite: (
    nextVal: number,
    momentaryFlags?: { holdMomentary?: boolean; releaseMomentary?: boolean }
  ) => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const mode = widget.config.buttonMode ?? 'momentary';
  const pressValue = widget.config.pressValue ?? 1;
  const releaseValue = widget.config.releaseValue ?? 0;
  const pulseDurationMs = Math.max(
    20,
    Math.min(60000, Math.round(widget.config.pulseDurationMs ?? 250))
  );
  const stepDelta = widget.config.stepDelta ?? 1;
  const stepWrap = widget.config.stepWrap === true;
  const minBound = widget.config.min ?? widget.binding?.min ?? 0;
  const maxBound = widget.config.max ?? widget.binding?.max ?? 100;
  const requireConfirm = widget.config.requireConfirm === true;
  const confirmPrompt =
    widget.config.confirmPrompt?.trim() || t('simWdg.button.confirmPromptFallback');
  const hotkeyBadge = formatHotkeyBadge(widget.config.hotkey);
  const label = widget.config.buttonLabel || widget.title;
  const accentHex = ACCENT_HEX_MAP[widget.accentColor];

  const [momentaryPressed, setMomentaryPressed] = useState<boolean>(false);
  const [pulseActive, setPulseActive] = useState<boolean>(false);
  const [armedUntilMs, setArmedUntilMs] = useState<number | null>(null);
  const [armedRemainingMs, setArmedRemainingMs] = useState<number>(0);

  const momentaryPressedRef = useRef<boolean>(false);
  const pulseTimerRef = useRef<number | null>(null);
  const armTimerRef = useRef<number | null>(null);
  const armedUntilRef = useRef<number | null>(null);
  const onWriteRef = useRef(onWrite);
  onWriteRef.current = onWrite;

  const cycleOptions = useMemo(
    () => resolveEffectiveCycleOptions(widget),
    [widget]
  );

  const cycleMeta = useMemo(() => {
    const activeIdx = cycleOptions.findIndex(
      (opt) => Math.abs(opt.value - value) < 1e-5
    );
    const currentOpt = activeIdx >= 0 ? cycleOptions[activeIdx] : null;
    const nextIdx = activeIdx >= 0 ? (activeIdx + 1) % cycleOptions.length : 0;
    const nextOpt = cycleOptions[nextIdx] ?? { label: 'ON', value: pressValue };
    return {
      currentLabel: currentOpt ? currentOpt.label : `${value}`,
      nextOption: nextOpt,
    };
  }, [cycleOptions, pressValue, value]);

  const clearPulseTimer = useCallback(() => {
    if (pulseTimerRef.current !== null) {
      window.clearTimeout(pulseTimerRef.current);
      pulseTimerRef.current = null;
    }
  }, []);

  const disarmGuard = useCallback(() => {
    if (armTimerRef.current !== null) {
      window.clearInterval(armTimerRef.current);
      armTimerRef.current = null;
    }
    armedUntilRef.current = null;
    setArmedUntilMs(null);
    setArmedRemainingMs(0);
  }, []);

  const armGuard = useCallback(() => {
    if (armTimerRef.current !== null) {
      window.clearInterval(armTimerRef.current);
    }
    const deadline = performance.now() + GUARD_AUTO_DISARM_MS;
    armedUntilRef.current = deadline;
    setArmedUntilMs(deadline);
    setArmedRemainingMs(GUARD_AUTO_DISARM_MS);

    armTimerRef.current = window.setInterval(() => {
      const target = armedUntilRef.current;
      if (target === null) {
        disarmGuard();
        return;
      }
      const rem = Math.max(0, target - performance.now());
      if (rem <= 0) {
        disarmGuard();
      } else {
        setArmedRemainingMs(rem);
      }
    }, 80);
  }, [disarmGuard]);

  // Clean up timers on unmount or if stimulation becomes unavailable
  useEffect(() => {
    if (!canStimulate) {
      disarmGuard();
      clearPulseTimer();
      setPulseActive(false);
      if (momentaryPressedRef.current) {
        momentaryPressedRef.current = false;
        setMomentaryPressed(false);
      }
    }
  }, [canStimulate, clearPulseTimer, disarmGuard]);

  useEffect(() => {
    return () => {
      clearPulseTimer();
      if (armTimerRef.current !== null) {
        window.clearInterval(armTimerRef.current);
        armTimerRef.current = null;
      }
    };
  }, [clearPulseTimer]);

  const executeSingleTriggerAction = useCallback(() => {
    if (!canStimulate) return;

    if (mode === 'toggle') {
      const cur = signalKey ? runtimeBus.getValue(signalKey, value) : value;
      const currentlyLatched = Math.abs(cur - pressValue) < 1e-5;
      onWriteRef.current(currentlyLatched ? releaseValue : pressValue);
      return;
    }

    if (mode === 'pulse') {
      clearPulseTimer();
      setPulseActive(true);
      onWriteRef.current(pressValue, { holdMomentary: true });
      const scheduledRelease = releaseValue;
      pulseTimerRef.current = window.setTimeout(() => {
        pulseTimerRef.current = null;
        setPulseActive(false);
        onWriteRef.current(scheduledRelease, { releaseMomentary: true });
      }, pulseDurationMs);
      return;
    }

    if (mode === 'step') {
      const cur = signalKey ? runtimeBus.getValue(signalKey, value) : value;
      const rawNext = cur + stepDelta;
      let nextVal: number;
      if (stepWrap && maxBound > minBound) {
        if (rawNext > maxBound + 1e-9) {
          nextVal = minBound;
        } else if (rawNext < minBound - 1e-9) {
          nextVal = maxBound;
        } else {
          nextVal = Math.max(minBound, Math.min(maxBound, rawNext));
        }
      } else {
        nextVal = Math.max(minBound, Math.min(maxBound, rawNext));
      }
      onWriteRef.current(Number(nextVal.toFixed(6)));
      return;
    }

    if (mode === 'cycle') {
      const cur = signalKey ? runtimeBus.getValue(signalKey, value) : value;
      const idx = cycleOptions.findIndex(
        (opt) => Math.abs(opt.value - cur) < 1e-5
      );
      const nextIdx = idx >= 0 ? (idx + 1) % cycleOptions.length : 0;
      const nextOpt = cycleOptions[nextIdx];
      if (nextOpt) {
        onWriteRef.current(nextOpt.value);
      }
    }
  }, [
    canStimulate,
    clearPulseTimer,
    cycleOptions,
    maxBound,
    minBound,
    mode,
    pressValue,
    pulseDurationMs,
    releaseValue,
    runtimeBus,
    signalKey,
    stepDelta,
    stepWrap,
    value,
  ]);

  const handleMomentaryDown = useCallback(() => {
    if (!canStimulate || mode !== 'momentary') return;
    if (requireConfirm && armedUntilRef.current === null) {
      armGuard();
      return;
    }
    if (requireConfirm) {
      disarmGuard();
    }
    momentaryPressedRef.current = true;
    setMomentaryPressed(true);
    onWriteRef.current(pressValue, { holdMomentary: true });
  }, [armGuard, canStimulate, disarmGuard, mode, pressValue, requireConfirm]);

  const handleMomentaryUp = useCallback(() => {
    if (!canStimulate || mode !== 'momentary' || !momentaryPressedRef.current) {
      return;
    }
    momentaryPressedRef.current = false;
    setMomentaryPressed(false);
    onWriteRef.current(releaseValue, { releaseMomentary: true });
  }, [canStimulate, mode, releaseValue]);

  const handleSingleClick = useCallback(() => {
    if (!canStimulate || mode === 'momentary') return;
    if (requireConfirm && armedUntilRef.current === null) {
      armGuard();
      return;
    }
    if (requireConfirm) {
      disarmGuard();
    }
    executeSingleTriggerAction();
  }, [
    armGuard,
    canStimulate,
    disarmGuard,
    executeSingleTriggerAction,
    mode,
    requireConfirm,
  ]);

  // Register hotkey handler on runtimeBus so RUN mode window keydown/keyup drives identical behavior
  useEffect(() => {
    if (!widget.config.hotkey) return;
    return runtimeBus.registerButtonHotkeyHandler(widget.id, {
      onKeyDown: () => {
        if (mode === 'momentary') {
          handleMomentaryDown();
        } else {
          handleSingleClick();
        }
      },
      onKeyUp: () => {
        if (mode === 'momentary') {
          handleMomentaryUp();
        }
      },
    });
  }, [
    handleMomentaryDown,
    handleMomentaryUp,
    handleSingleClick,
    mode,
    runtimeBus,
    widget.config.hotkey,
    widget.id,
  ]);

  const isArmed = armedUntilMs !== null;
  const isLatchedOrActive =
    mode === 'toggle'
      ? Math.abs(value - pressValue) < 1e-5
      : mode === 'pulse'
        ? pulseActive || Math.abs(value - pressValue) < 1e-5
        : mode === 'momentary'
          ? momentaryPressed || Math.abs(value - pressValue) < 1e-5
          : false;

  const countdownSecText = (armedRemainingMs / 1000).toFixed(1);

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between gap-1.5 p-2 font-mono tabular-nums">
      <div className="relative flex flex-1 min-h-0">
        <button
          type="button"
          disabled={!canStimulate}
          aria-pressed={isLatchedOrActive}
          onClick={mode !== 'momentary' ? handleSingleClick : undefined}
          onPointerDown={mode === 'momentary' ? handleMomentaryDown : undefined}
          onPointerUp={mode === 'momentary' ? handleMomentaryUp : undefined}
          onPointerLeave={mode === 'momentary' ? handleMomentaryUp : undefined}
          onPointerCancel={mode === 'momentary' ? handleMomentaryUp : undefined}
          onKeyDown={
            mode === 'momentary'
              ? (e) => {
                  if ((e.key === ' ' || e.key === 'Enter') && !e.repeat) {
                    e.preventDefault();
                    handleMomentaryDown();
                  }
                }
              : undefined
          }
          onKeyUp={
            mode === 'momentary'
              ? (e) => {
                  if (e.key === ' ' || e.key === 'Enter') {
                    e.preventDefault();
                    handleMomentaryUp();
                  }
                }
              : undefined
          }
          className={`relative flex h-full w-full flex-col items-center justify-center gap-0.5 rounded-[2px] border px-2.5 py-1.5 text-xs font-bold uppercase tracking-wider transition-colors ${
            canStimulate ? 'cursor-pointer' : 'cursor-not-allowed opacity-65'
          }`}
          style={
            isArmed
              ? {
                  backgroundColor: 'var(--status-warn-bg)',
                  borderColor: 'var(--status-warn)',
                  color: 'var(--status-warn)',
                }
              : isLatchedOrActive
                ? {
                    backgroundColor: `${accentHex}28`,
                    borderColor: accentHex,
                    color: 'var(--text-ink)',
                  }
                : {
                    backgroundColor: 'var(--bg-elevated)',
                    borderColor: 'var(--border-strong)',
                    color: 'var(--text-ink)',
                  }
          }
        >
          {/* Crisp top status / guard / armed LED bar */}
          <span
            className="absolute top-0 right-0 left-0 h-[2px]"
            style={{
              backgroundColor: isArmed
                ? 'var(--status-warn)'
                : isLatchedOrActive
                  ? accentHex
                  : 'transparent',
            }}
            aria-hidden="true"
          />

          {/* Top corner badges: Guarded lock (left) + Hotkey / Step / Pulse badges (right) */}
          {(requireConfirm || hotkeyBadge || mode === 'step' || mode === 'pulse') && (
            <span className="pointer-events-none absolute top-1 right-1.5 left-1.5 flex items-center justify-between gap-1 text-[9px] font-semibold">
              <span className="inline-flex items-center gap-1">
                {requireConfirm && (
                  <span
                    className="inline-flex items-center gap-0.5 rounded-[2px] border px-1 py-[1px]"
                    style={
                      isArmed
                        ? {
                            backgroundColor: 'var(--status-critical-bg)',
                            borderColor: 'var(--status-critical-border)',
                            color: 'var(--status-critical)',
                          }
                        : {
                            backgroundColor: 'var(--bg-canvas)',
                            borderColor: 'var(--border-hairline)',
                            color: 'var(--text-muted)',
                          }
                    }
                  >
                    <ShieldAlert className="h-2.5 w-2.5 shrink-0" aria-hidden="true" />
                    <span>{isArmed ? t('simWdg.button.armed', { sec: countdownSecText }) : t('simWdg.button.guardConfirm')}</span>
                  </span>
                )}
              </span>

              <span className="inline-flex items-center gap-1">
                {mode === 'step' && (
                  <span
                    className="rounded-[2px] border px-1 py-[1px] text-[9px] font-bold"
                    style={{
                      backgroundColor: `${accentHex}1F`,
                      borderColor: `${accentHex}80`,
                      color: accentHex,
                    }}
                  >
                    {formatStepDeltaBadge(stepDelta)}
                  </span>
                )}
                {mode === 'pulse' && (
                  <span
                    className="inline-flex items-center gap-0.5 rounded-[2px] border px-1 py-[1px] text-[9px]"
                    style={
                      pulseActive
                        ? {
                            backgroundColor: `${accentHex}30`,
                            borderColor: accentHex,
                            color: 'var(--text-ink)',
                          }
                        : {
                            backgroundColor: 'var(--bg-canvas)',
                            borderColor: 'var(--border-hairline)',
                            color: 'var(--text-muted)',
                          }
                    }
                  >
                    <Zap className="h-2.5 w-2.5 shrink-0" aria-hidden="true" />
                    <span>{pulseDurationMs} ms</span>
                  </span>
                )}
                {hotkeyBadge && (
                  <kbd className="rounded-[2px] border border-hairline bg-canvas px-1 py-[1px] font-mono text-[9px] font-semibold text-subtle">
                    [{hotkeyBadge}]
                  </kbd>
                )}
              </span>
            </span>
          )}

          {isArmed ? (
            <span className="mt-2 line-clamp-2 px-1 text-center text-[10px] font-bold normal-case tracking-normal">
              {confirmPrompt}
            </span>
          ) : (
            <>
              <span className="max-w-full truncate px-1">{label}</span>
              {mode === 'cycle' && (
                <span className="max-w-full truncate text-[9px] font-normal text-muted">
                  <strong className="text-ink">{cycleMeta.currentLabel}</strong>{' '}
                  <span className="text-subtle">→ {cycleMeta.nextOption.label}</span>
                </span>
              )}
            </>
          )}
        </button>

        {/* Sibling mini Cancel button when Guarded Switch Cover is ARMED (avoids nested <button>) */}
        {isArmed && (
          <button
            type="button"
            onPointerDown={(e) => e.stopPropagation()}
            onClick={(e) => {
              e.stopPropagation();
              disarmGuard();
            }}
            className="absolute right-1.5 bottom-1 z-10 cursor-pointer rounded-[2px] border border-strong bg-canvas px-1.5 py-0.5 text-[9px] font-semibold uppercase tracking-wider text-muted transition-colors hover:border-focus hover:text-ink"
          >
            {t('simWdg.button.cancel')}
          </button>
        )}
      </div>

      <div className="flex items-center justify-between gap-1 text-[9px] text-muted">
        <span className="truncate">
          {formatButtonModeShortTag(mode)}
          {mode === 'step' && stepWrap ? ' (WRAP)' : ''} · {t('simWdg.button.out')}:{' '}
          <strong className="text-ink">{value}</strong>
          {widget.binding?.unit ? ` ${widget.binding.unit}` : ''}
        </span>
        {isLiveBridgeReadOnly && <ReadOnlyCloudLockStrip />}
      </div>
    </div>
  );
}

function CheckboxWidgetView({
  widget,
  value,
  canStimulate,
  isLiveBridgeReadOnly,
  onWrite,
}: {
  widget: SimulationWidgetDto;
  value: number;
  canStimulate: boolean;
  isLiveBridgeReadOnly: boolean;
  onWrite: (nextVal: number) => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const checkedVal = widget.config.checkedValue ?? 1;
  const uncheckedVal = widget.config.uncheckedValue ?? 0;
  const label = widget.config.checkLabel || widget.title;
  const isChecked = Math.abs(value - checkedVal) < 1e-5;
  const accentHex = ACCENT_HEX_MAP[widget.accentColor];

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between gap-1.5 p-2.5 font-mono tabular-nums">
      <button
        type="button"
        role="switch"
        aria-checked={isChecked}
        disabled={!canStimulate}
        onClick={() => {
          if (!canStimulate) return;
          onWrite(isChecked ? uncheckedVal : checkedVal);
        }}
        className={`flex items-center justify-between gap-2 rounded-[2px] border px-2.5 py-1.5 text-left transition-colors ${
          canStimulate ? 'cursor-pointer' : 'cursor-not-allowed opacity-65'
        }`}
        style={
          isChecked
            ? {
                backgroundColor: `${accentHex}1A`,
                borderColor: accentHex,
              }
            : {
                backgroundColor: 'var(--bg-canvas)',
                borderColor: 'var(--border-hairline)',
              }
        }
      >
        <span className="truncate text-xs font-semibold text-ink">{label}</span>
        <span
          className="shrink-0 rounded-[2px] border px-1.5 py-0.5 text-[10px] font-bold uppercase"
          style={
            isChecked
              ? {
                  backgroundColor: accentHex,
                  borderColor: accentHex,
                  color: '#ffffff',
                }
              : {
                  backgroundColor: 'var(--bg-elevated)',
                  borderColor: 'var(--border-strong)',
                  color: 'var(--text-muted)',
                }
          }
        >
          {isChecked ? t('simWdg.checkbox.on') : t('simWdg.checkbox.off')}
        </span>
      </button>

      <div className="flex items-center justify-between gap-1 text-[9px] text-muted">
        <span>
          {t('simWdg.checkbox.busVal')}: <strong className="text-ink">{value}</strong> ({uncheckedVal}
          /{checkedVal})
        </span>
        {isLiveBridgeReadOnly && <ReadOnlyCloudLockStrip />}
      </div>
    </div>
  );
}

function ComboBoxWidgetView({
  widget,
  value,
  schemaSig,
  canStimulate,
  isLiveBridgeReadOnly,
  onWrite,
}: {
  widget: SimulationWidgetDto;
  value: number;
  schemaSig: SignalSchemaDto | null;
  canStimulate: boolean;
  isLiveBridgeReadOnly: boolean;
  onWrite: (nextVal: number) => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const options = useMemo(() => {
    if (widget.config.options && widget.config.options.length > 0) {
      return widget.config.options;
    }
    if (schemaSig && Object.keys(schemaSig.enumTable).length > 0) {
      return enumTableToComboOptions(schemaSig.enumTable);
    }
    return [
      { label: t('simWdg.combo.defaultOff'), value: 0 },
      { label: t('simWdg.combo.defaultOn'), value: 1 },
    ];
  }, [schemaSig, t, widget.config.options]);

  const rounded = Math.round(value);
  const hasMatchingOption = options.some(
    (opt) => Math.abs(opt.value - value) < 1e-5
  );

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between gap-1.5 p-2.5 font-mono tabular-nums">
      <select
        aria-label={widget.title}
        disabled={!canStimulate}
        value={hasMatchingOption ? String(value) : String(rounded)}
        onChange={(e) => {
          if (!canStimulate) return;
          const next = Number(e.target.value);
          if (Number.isFinite(next)) {
            onWrite(next);
          }
        }}
        className="h-8 w-full cursor-pointer rounded-[2px] border border-strong bg-canvas px-2 text-xs font-semibold text-ink disabled:cursor-not-allowed disabled:opacity-65"
      >
        {!hasMatchingOption && (
          <option value={String(rounded)}>{t('simWdg.combo.rawOption', { val: rounded })}</option>
        )}
        {options.map((opt) => (
          <option key={`${opt.value}-${opt.label}`} value={String(opt.value)}>
            {opt.label}
          </option>
        ))}
      </select>

      <div className="flex items-center justify-between gap-1 text-[9px] text-muted">
        <span>
          {t('simWdg.combo.selected')}: <strong className="text-ink">{value}</strong> (
          {t('simWdg.combo.states', { count: options.length })})
        </span>
        {isLiveBridgeReadOnly && <ReadOnlyCloudLockStrip />}
      </div>
    </div>
  );
}

function SliderWidgetView({
  widget,
  value,
  canStimulate,
  isLiveBridgeReadOnly,
  onWrite,
}: {
  widget: SimulationWidgetDto;
  value: number;
  canStimulate: boolean;
  isLiveBridgeReadOnly: boolean;
  onWrite: (nextVal: number) => void;
}): React.JSX.Element {
  const { t } = useI18n();
  const min = widget.config.min ?? widget.binding?.min ?? 0;
  const max = widget.config.max ?? widget.binding?.max ?? 100;
  const step = widget.config.step ?? 1;
  const showNumeric = widget.config.showNumericInput ?? true;
  const decimals = widget.binding?.decimals ?? 1;
  const unit = widget.binding?.unit ?? '';
  const accentHex = ACCENT_HEX_MAP[widget.accentColor];

  const clampVal = (v: number): number => {
    const clamped = Math.max(min, Math.min(max, v));
    return Number(clamped.toFixed(Math.max(decimals, 3)));
  };

  return (
    <div className="flex h-full w-full min-h-0 flex-col justify-between gap-1.5 p-2.5 font-mono tabular-nums">
      <div className="flex items-center justify-between gap-2">
        <div className="flex items-center gap-1">
          <button
            type="button"
            disabled={!canStimulate}
            onClick={() => onWrite(clampVal(value - step))}
            aria-label={t('simWdg.slider.stepDown')}
            className="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-[2px] border border-hairline bg-elevated text-ink hover:border-strong disabled:cursor-not-allowed disabled:opacity-50"
          >
            <Minus className="h-3 w-3" />
          </button>
          <button
            type="button"
            disabled={!canStimulate}
            onClick={() => onWrite(clampVal(value + step))}
            aria-label={t('simWdg.slider.stepUp')}
            className="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-[2px] border border-hairline bg-elevated text-ink hover:border-strong disabled:cursor-not-allowed disabled:opacity-50"
          >
            <Plus className="h-3 w-3" />
          </button>
        </div>

        <div className="flex items-center gap-1.5">
          {showNumeric ? (
            <input
              type="number"
              aria-label={t('simWdg.slider.numericInputAria', { title: widget.title })}
              disabled={!canStimulate}
              min={min}
              max={max}
              step={step}
              value={Number(value.toFixed(decimals))}
              onChange={(e) => {
                const parsed = Number(e.target.value);
                if (Number.isFinite(parsed)) {
                  onWrite(clampVal(parsed));
                }
              }}
              className="h-6 w-20 rounded-[2px] border border-hairline bg-canvas px-1.5 text-right text-xs font-semibold text-ink disabled:cursor-not-allowed disabled:opacity-60"
            />
          ) : (
            <span className="text-xs font-bold text-ink">
              {value.toFixed(decimals)}
            </span>
          )}
          {unit && <span className="text-[10px] text-muted">{unit}</span>}
        </div>
      </div>

      <input
        type="range"
        aria-label={widget.title}
        disabled={!canStimulate}
        min={min}
        max={max}
        step={step}
        value={Math.max(min, Math.min(max, value))}
        onChange={(e) => {
          const parsed = Number(e.target.value);
          if (Number.isFinite(parsed)) {
            onWrite(clampVal(parsed));
          }
        }}
        style={{ accentColor: accentHex }}
        className="h-2 w-full cursor-pointer rounded-none bg-canvas disabled:cursor-not-allowed disabled:opacity-60"
      />

      <div className="flex items-center justify-between gap-1 text-[9px] text-muted">
        <span>
          [{min} .. {max}] {t('simWdg.slider.step')} {step}
        </span>
        {isLiveBridgeReadOnly && <ReadOnlyCloudLockStrip />}
      </div>
    </div>
  );
}

const KNOB_SWEEP_DEG = 135; // -135° .. +135° (270° travel, like a volume pot)
const KNOB_RADIUS = 38;

function knobPoint(angleDeg: number, r: number): { x: number; y: number } {
  const rad = (angleDeg * Math.PI) / 180;
  return { x: 50 + r * Math.sin(rad), y: 50 - r * Math.cos(rad) };
}

function knobArc(fromDeg: number, toDeg: number, r: number): string {
  const a = knobPoint(fromDeg, r);
  const b = knobPoint(toDeg, r);
  const large = toDeg - fromDeg > 180 ? 1 : 0;
  return `M ${a.x.toFixed(2)} ${a.y.toFixed(2)} A ${r} ${r} 0 ${large} 1 ${b.x.toFixed(2)} ${b.y.toFixed(2)}`;
}

function KnobWidgetView({
  widget,
  value,
  canStimulate,
  isLiveBridgeReadOnly,
  onWrite,
}: {
  widget: SimulationWidgetDto;
  value: number;
  canStimulate: boolean;
  isLiveBridgeReadOnly: boolean;
  onWrite: (nextVal: number) => void;
}): React.JSX.Element {
  const min = widget.config.min ?? widget.binding?.min ?? 0;
  const max = widget.config.max ?? widget.binding?.max ?? 100;
  const span = max - min;
  const step = widget.config.step && widget.config.step > 0 ? widget.config.step : 1;
  const decimals = widget.binding?.decimals ?? 1;
  const unit = widget.binding?.unit ?? '';
  const accentHex = ACCENT_HEX_MAP[widget.accentColor];
  const svgRef = useRef<SVGSVGElement | null>(null);
  const draggingRef = useRef(false);

  const normalize = (v: number): number =>
    span > 0 ? Math.max(0, Math.min(1, (v - min) / span)) : 0;

  const snap = (v: number): number => {
    const stepped = min + Math.round((v - min) / step) * step;
    const clamped = Math.max(min, Math.min(max, stepped));
    return Number(clamped.toFixed(Math.max(decimals, 3)));
  };

  const frac = normalize(value);
  const angle = -KNOB_SWEEP_DEG + frac * 2 * KNOB_SWEEP_DEG;

  const writeFromPointer = (clientX: number, clientY: number): void => {
    const el = svgRef.current;
    if (!el || span <= 0) return;
    const rect = el.getBoundingClientRect();
    const dx = clientX - (rect.left + rect.width / 2);
    const dy = clientY - (rect.top + rect.height / 2);
    if (dx === 0 && dy === 0) return;
    // 0° = straight up, clockwise positive, range (-180, 180]
    let deg = (Math.atan2(dx, -dy) * 180) / Math.PI;
    // Dead zone at the bottom snaps to the nearest end stop
    if (deg > KNOB_SWEEP_DEG) deg = KNOB_SWEEP_DEG;
    if (deg < -KNOB_SWEEP_DEG) deg = -KNOB_SWEEP_DEG;
    const next = snap(min + ((deg + KNOB_SWEEP_DEG) / (2 * KNOB_SWEEP_DEG)) * span);
    if (next !== value) onWrite(next);
  };

  const nudge = (dir: 1 | -1, mult: number): void => {
    onWrite(snap(value + dir * step * mult));
  };

  const track = knobArc(-KNOB_SWEEP_DEG, KNOB_SWEEP_DEG, KNOB_RADIUS);
  const active = frac > 0 ? knobArc(-KNOB_SWEEP_DEG, angle, KNOB_RADIUS) : null;
  const tip = knobPoint(angle, KNOB_RADIUS - 6);
  const tipIn = knobPoint(angle, KNOB_RADIUS - 22);

  return (
    <div className="flex h-full w-full min-h-0 flex-col items-center justify-between gap-1 p-2 font-mono tabular-nums">
      <svg
        ref={svgRef}
        viewBox="0 0 100 100"
        role="slider"
        tabIndex={canStimulate ? 0 : -1}
        aria-label={widget.title}
        aria-valuemin={min}
        aria-valuemax={max}
        aria-valuenow={Number(value.toFixed(decimals))}
        aria-disabled={!canStimulate}
        className={`min-h-0 w-full flex-1 touch-none select-none ${
          canStimulate ? 'cursor-grab active:cursor-grabbing' : 'cursor-not-allowed opacity-60'
        }`}
        onPointerDown={(e) => {
          if (!canStimulate) return;
          draggingRef.current = true;
          e.currentTarget.setPointerCapture(e.pointerId);
          writeFromPointer(e.clientX, e.clientY);
        }}
        onPointerMove={(e) => {
          if (!draggingRef.current || !canStimulate) return;
          writeFromPointer(e.clientX, e.clientY);
        }}
        onPointerUp={(e) => {
          draggingRef.current = false;
          if (e.currentTarget.hasPointerCapture(e.pointerId)) {
            e.currentTarget.releasePointerCapture(e.pointerId);
          }
        }}
        onPointerCancel={() => {
          draggingRef.current = false;
        }}
        onWheel={(e) => {
          if (!canStimulate) return;
          nudge(e.deltaY < 0 ? 1 : -1, e.shiftKey ? 10 : 1);
        }}
        onDoubleClick={() => {
          if (canStimulate) onWrite(snap(min));
        }}
        onKeyDown={(e) => {
          if (!canStimulate) return;
          const mult = e.shiftKey ? 10 : 1;
          if (e.key === 'ArrowUp' || e.key === 'ArrowRight') {
            e.preventDefault();
            nudge(1, mult);
          } else if (e.key === 'ArrowDown' || e.key === 'ArrowLeft') {
            e.preventDefault();
            nudge(-1, mult);
          } else if (e.key === 'Home') {
            e.preventDefault();
            onWrite(snap(min));
          } else if (e.key === 'End') {
            e.preventDefault();
            onWrite(snap(max));
          }
        }}
      >
        <path d={track} fill="none" stroke="var(--border-strong)" strokeWidth={5} strokeLinecap="round" />
        {active && (
          <path d={active} fill="none" stroke={accentHex} strokeWidth={5} strokeLinecap="round" />
        )}
        <circle cx={50} cy={50} r={KNOB_RADIUS - 10} fill="var(--bg-elevated)" stroke="var(--border-hairline)" strokeWidth={1.5} />
        <line
          x1={tipIn.x}
          y1={tipIn.y}
          x2={tip.x}
          y2={tip.y}
          stroke={accentHex}
          strokeWidth={3.5}
          strokeLinecap="round"
        />
        <text
          x={50}
          y={54}
          textAnchor="middle"
          className="fill-current text-ink"
          style={{ fontSize: 11, fontWeight: 700 }}
        >
          {value.toFixed(decimals)}
        </text>
      </svg>

      <div className="flex w-full items-center justify-between gap-1 text-[9px] text-muted">
        <span>
          {min}
          {unit && ` ${unit}`} .. {max}
          {unit && ` ${unit}`}
        </span>
        {isLiveBridgeReadOnly && <ReadOnlyCloudLockStrip />}
      </div>
    </div>
  );
}

function SimTextboxWidget({
  widget,
  runtimeBus,
  signalKey,
  value,
  schemaSig,
  isRunMode,
  canStimulate,
  isLiveBridgeReadOnly,
  onWrite,
  adapterOverride,
}: {
  widget: SimulationWidgetDto;
  runtimeBus: SimulationRuntimeBus;
  signalKey: string | null;
  value: number;
  schemaSig: SignalSchemaDto | null;
  isRunMode: boolean;
  canStimulate: boolean;
  isLiveBridgeReadOnly: boolean;
  onWrite: (nextVal: number) => void;
  adapterOverride?: TextboxAdapter;
}): React.JSX.Element {
  const { t } = useI18n();
  const cfg = widget.config;
  const binding = widget.binding;
  const mode = cfg.textMode ?? 'display';
  const format = cfg.textFormat ?? 'decimal';
  const decimals = binding?.decimals ?? 1;
  const unit = binding?.unit ?? '';
  const min = cfg.min ?? binding?.min ?? 0;
  const max = cfg.max ?? binding?.max ?? 100;

  const busBytes = useRuntimeBytesValue(runtimeBus, signalKey);
  const msgBytes = useRuntimeMessageBytes(
    runtimeBus,
    binding?.messageKey ?? null,
    cfg.textByteOffset ?? 0,
    cfg.textByteLength ?? 0
  );
  const bytes = busBytes ?? msgBytes;

  const mergedEnum = useMemo<Record<string, string>>(
    () => ({ ...(schemaSig?.enumTable ?? {}), ...(cfg.enumMap ?? {}) }),
    [cfg.enumMap, schemaSig?.enumTable]
  );
  const rawInfo = useMemo(
    () => physicalToRawIntAndHex(value, binding, schemaSig),
    [binding, schemaSig, value]
  );

  let liveDisplay: string | null;
  let editSeed: string;
  switch (format) {
    case 'ascii':
      liveDisplay = bytes ? decodeAscii(bytes) : null;
      editSeed = liveDisplay ?? '';
      break;
    case 'hex':
      liveDisplay = bytes ? formatHexBytes(bytes) : rawInfo.hex;
      editSeed = bytes ? formatHexBytes(bytes) : rawInfo.hex.replace(/^0x/i, '');
      break;
    case 'enum': {
      const key = String(Math.round(value));
      const label = mergedEnum[key];
      liveDisplay = label ? `${key} : ${label}` : t('simWdg.enum.raw', { val: Math.round(value) });
      editSeed = key;
      break;
    }
    default:
      liveDisplay = value.toFixed(decimals);
      editSeed = value.toFixed(decimals);
  }

  const onWriteRef = useRef(onWrite);
  onWriteRef.current = onWrite;

  const defaultAdapter = useMemo<TextboxAdapter>(() => {
    const toPhysical = (text: string): { ok: true; value: number } | { ok: false } => {
      if (format === 'decimal') {
        const parsed = parseDecimalNumber(text);
        return parsed.ok ? { ok: true, value: parsed.value } : { ok: false };
      }
      if (format === 'hex') {
        const parsed = parseHexInteger(text);
        if (!parsed.ok) return { ok: false };
        const factor = schemaSig?.factor ?? (binding && binding.factor !== 0 ? binding.factor : 1);
        const offset = schemaSig?.offset ?? binding?.offset ?? 0;
        return { ok: true, value: parsed.value * factor + offset };
      }
      return { ok: false };
    };
    return {
      validate: (text) => {
        if (format === 'decimal') {
          const parsed = parseDecimalNumber(text);
          return parsed.ok ? { ok: true } : { ok: false, errorKey: parsed.errorKey };
        }
        if (format === 'hex') {
          const parsed = parseHexInteger(text);
          return parsed.ok ? { ok: true } : { ok: false, errorKey: parsed.errorKey };
        }
        return { ok: false, errorKey: 'textbox.err.unsupportedFormat' };
      },
      send: (text): Promise<TextboxSendOutcome> => {
        const phys = toPhysical(text);
        if (!phys.ok) {
          return Promise.resolve({ tone: 'error', message: t('textbox.err.invalidNumber') });
        }
        const clamped = Math.max(min, Math.min(max, phys.value));
        onWriteRef.current(clamped);
        const wasClamped = Math.abs(clamped - phys.value) > 1e-9;
        return Promise.resolve(
          wasClamped
            ? {
                tone: 'warn',
                message: t('textbox.result.clamped', {
                  requested: Number(phys.value.toFixed(4)),
                  sent: Number(clamped.toFixed(4)),
                }),
              }
            : {
                tone: 'ok',
                message: t('textbox.result.sent', { value: Number(clamped.toFixed(4)) }),
              }
        );
      },
      describe: (text) => {
        const phys = toPhysical(text);
        const sent = phys.ok ? Math.max(min, Math.min(max, phys.value)) : NaN;
        return [
          `${binding?.messageName ?? ''} :: ${binding?.signalName ?? ''}`,
          `${text} → ${Number.isFinite(sent) ? sent : '?'} ${unit}`.trim(),
        ];
      },
    };
  }, [binding, format, max, min, schemaSig, t, unit]);

  return (
    <TextboxWidgetView
      mode={mode}
      format={format}
      liveDisplay={liveDisplay}
      unit={format === 'decimal' ? unit : ''}
      editSeed={editSeed}
      isRunMode={isRunMode}
      canEdit={canStimulate}
      lockedLabel={isLiveBridgeReadOnly ? t('simWdg.lock.listenOnlyTag') : null}
      placeholder={cfg.placeholder}
      maxLength={cfg.maxLength}
      sendOnEnter={cfg.sendOnEnter ?? true}
      confirmBeforeSend={cfg.confirmBeforeSend ?? adapterOverride !== undefined}
      adapter={adapterOverride ?? defaultAdapter}
      accentHex={ACCENT_HEX_MAP[widget.accentColor]}
    />
  );
}

export function SimulationWidgetBody({
  widget,
  runtimeBus,
  isRunMode,
  telemetrySource,
  activeSchema,
  allBindings,
  isLiveBusArmed = false,
  onLiveTransmitSignal,
  onStimulus,
  textboxAdapter,
  canMutate = false,
  groupChildCount = 0,
  onQuickAddToGroup,
}: SimulationWidgetBodyProps): React.JSX.Element {
  const { t } = useI18n();
  const obdPid = widget.kind === 'gauge' && !onStimulus
    ? PID_CATALOG.find((entry) => entry.pid === widget.config.gaugeObdPid)
    : undefined;
  const signalKey = !obdPid && widget.binding
    ? makeSignalBusKey(widget.binding.messageKey, widget.binding.signalName)
    : null;
  const fallbackVal =
    widget.binding && widget.binding.min <= 0 && widget.binding.max >= 0
      ? 0
      : (widget.binding?.min ?? 0);

  const liveValue = useRuntimeSignalValue(runtimeBus, signalKey, fallbackVal);
  const peakValue = useRuntimePeakValue(runtimeBus, signalKey, fallbackVal);

  const schemaSig = useMemo(
    () => findBoundSchemaSignal(widget.binding, activeSchema),
    [activeSchema, widget.binding]
  );

  if (widget.kind === 'group') {
    if (!isRunMode && groupChildCount === 0) {
      return (
        <div className="flex h-full w-full items-center justify-center p-3 font-mono">
          <div className="max-w-md space-y-2 rounded-[2px] border border-dashed border-strong bg-canvas px-3 py-2.5 text-center">
            <div className="text-[10px] font-semibold uppercase tracking-wider text-muted">
              {t('simWdg.group.emptyTitle')}
            </div>
            {canMutate && onQuickAddToGroup && (
              <div className="flex flex-wrap items-center justify-center gap-1">
                {EMPTY_GROUP_QUICK_KINDS.map((item) => (
                  <button
                    key={item.kind}
                    type="button"
                    onClick={(e) => {
                      e.stopPropagation();
                      onQuickAddToGroup(widget.id, item.kind);
                    }}
                    className="cursor-pointer rounded-[2px] border border-hairline bg-elevated px-2 py-0.5 font-mono text-[9px] font-semibold uppercase tracking-wider text-focus transition-colors hover:border-strong hover:text-ink"
                  >
                    [{item.label}]
                  </button>
                ))}
              </div>
            )}
          </div>
        </div>
      );
    }

    return (
      <div className="pointer-events-none h-full w-full" aria-hidden="true" />
    );
  }

  if (widget.kind === 'graph') {
    return (
      <SimulationGraphCanvas
        widget={widget}
        runtimeBus={runtimeBus}
        isRunMode={isRunMode}
      />
    );
  }

  if (widget.kind === 'map') {
    return (
      <SimulationMapWidget
        widget={widget}
        runtimeBus={runtimeBus}
        isRunMode={isRunMode}
        telemetrySource={telemetrySource}
        activeSchema={activeSchema}
        allBindings={allBindings}
      />
    );
  }

  if (!widget.binding) {
    return (
      <div className="flex h-full w-full items-center justify-center bg-canvas/50 p-2 text-center font-mono text-[10px] uppercase tracking-wider text-subtle">
        {t('simWdg.body.unbound')}
      </div>
    );
  }

  const isLocked = isRunMode && (
    telemetrySource === 'live_bridge' ? !isLiveBusArmed : false
  );
  const isLiveBridgeReadOnly = isLocked;
  const canStimulate = isRunMode && !isLocked;

  const handleWriteStimulus = (
    nextVal: number,
    flags?: { holdMomentary?: boolean; releaseMomentary?: boolean }
  ) => {
    if (!widget.binding || !canStimulate) return;
    if (onStimulus) {
      onStimulus(widget.binding, nextVal, flags);
      return;
    }
    runtimeBus.writeStimulus(widget.binding, nextVal, {
      ...flags,
      allBindings,
      schema: activeSchema,
    });
    if (telemetrySource === 'live_bridge' && isLiveBusArmed && onLiveTransmitSignal) {
      onLiveTransmitSignal(widget.binding, nextVal, widget.config.txCycleMs);
    }
  };

  switch (widget.kind) {
    case 'gauge':
      return obdPid
        ? <ObdGaugeWidgetView key={obdPid.pid} widget={widget} pid={obdPid} canRead={isRunMode && telemetrySource === 'live_bridge'} />
        : <GaugeWidgetView widget={widget} value={liveValue} />;
    case 'bar':
      return (
        <BarWidgetView
          widget={widget}
          value={liveValue}
          peakValue={peakValue}
          onResetPeak={() => {
            if (signalKey) runtimeBus.resetPeak(signalKey);
          }}
        />
      );
    case 'numeric':
      return (
        <NumericWidgetView
          widget={widget}
          value={liveValue}
          schemaSig={schemaSig}
        />
      );
    case 'led':
      return <LedWidgetView widget={widget} value={liveValue} />;
    case 'enum_badge':
      return (
        <EnumBadgeWidgetView
          widget={widget}
          value={liveValue}
          schemaSig={schemaSig}
        />
      );
    case 'gear':
      return (
        <GearIndicatorWidgetView
          widget={widget}
          value={liveValue}
          schemaSig={schemaSig}
        />
      );
    case 'button':
      return (
        <ButtonWidgetView
          widget={widget}
          runtimeBus={runtimeBus}
          signalKey={signalKey}
          value={liveValue}
          canStimulate={canStimulate}
          isLiveBridgeReadOnly={isLiveBridgeReadOnly}
          onWrite={handleWriteStimulus}
        />
      );
    case 'checkbox':
      return (
        <CheckboxWidgetView
          widget={widget}
          value={liveValue}
          canStimulate={canStimulate}
          isLiveBridgeReadOnly={isLiveBridgeReadOnly}
          onWrite={(v) => handleWriteStimulus(v)}
        />
      );
    case 'combobox':
      return (
        <ComboBoxWidgetView
          widget={widget}
          value={liveValue}
          schemaSig={schemaSig}
          canStimulate={canStimulate}
          isLiveBridgeReadOnly={isLiveBridgeReadOnly}
          onWrite={(v) => handleWriteStimulus(v)}
        />
      );
    case 'slider':
      return (
        <SliderWidgetView
          widget={widget}
          value={liveValue}
          canStimulate={canStimulate}
          isLiveBridgeReadOnly={isLiveBridgeReadOnly}
          onWrite={(v) => handleWriteStimulus(v)}
        />
      );
    case 'knob':
      return (
        <KnobWidgetView
          widget={widget}
          value={liveValue}
          canStimulate={canStimulate}
          isLiveBridgeReadOnly={isLiveBridgeReadOnly}
          onWrite={(v) => handleWriteStimulus(v)}
        />
      );
    case 'textbox':
      return (
        <SimTextboxWidget
          widget={widget}
          runtimeBus={runtimeBus}
          signalKey={signalKey}
          value={liveValue}
          schemaSig={schemaSig}
          isRunMode={isRunMode}
          canStimulate={canStimulate}
          isLiveBridgeReadOnly={isLiveBridgeReadOnly}
          onWrite={(v) => handleWriteStimulus(v)}
          adapterOverride={textboxAdapter}
        />
      );
  }
}
