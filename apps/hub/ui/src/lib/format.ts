import {
  safeText,
  type CloudEnvironment,
  type CloudState,
  type PairingState,
  type RecentError,
  type RuntimeSnapshot,
  type ServiceMode,
  type SnapshotSource,
  type SourceControl
} from './bridge';

export type Tone = 'neutral' | 'info' | 'success' | 'warning' | 'danger';
export type RemoteAccessState =
  'on' | 'off' | 'setup' | 'restart' | 'connecting' | 'degraded' | 'error';

/**
 * One agent row: identity and switch state come from the control projection,
 * while every status and reason comes from the canonical runtime snapshot.
 */
export type AgentStatus =
  | 'ready'
  | 'available'
  | 'connecting'
  | 'reconnecting'
  | 'notRunning'
  | 'error'
  | 'notConnected'
  | 'notAvailable'
  | 'conflict'
  | 'identityUnstable';

export interface Agent {
  id: string;
  product: string;
  label: string;
  remoteEnabled: boolean;
  canToggle: boolean;
  readOnly?: boolean;
  capabilities: string[];
  status: AgentStatus;
  detail: string | null;
  runtime: SnapshotSource | null;
  agentId: string | null;
  profile: string | null;
  clients: number;
  appServer: SourceControl['appServer'];
}

export function serviceModeLabel(mode: ServiceMode | null): string {
  if (mode === 'cloud') return 'Cloud';
  if (mode === 'standalone') return 'Standalone';
  return 'Not configured';
}

export function environmentLabel(environment: CloudEnvironment): string {
  if (environment === 'staging') return 'Staging';
  if (environment === 'production') return 'Production';
  return 'Local';
}

function runtimeStatus(source: SnapshotSource, remoteEnabled: boolean): AgentStatus {
  switch (source.state) {
    case 'attached':
      return remoteEnabled ? 'ready' : 'available';
    case 'connecting':
      return 'connecting';
    case 'stale':
      return 'reconnecting';
    case 'offline':
      return 'notRunning';
    case 'failed':
      return 'error';
  }
}

/**
 * Control-side status for a row the runtime snapshot does not cover. `ready`
 * and `off` are already expressed by the snapshot's attached/available split,
 * so they are not definitive here.
 */
function controlStatus(control: SourceControl): AgentStatus | null {
  switch (control.status) {
    case 'notRunning':
      return 'notRunning';
    case 'needsSetup':
      return 'notConnected';
    case 'needsRestart':
    case 'unsupported':
      return 'notAvailable';
    case 'identityUnstable':
      return 'identityUnstable';
    case 'error':
      return 'error';
    default:
      return null;
  }
}

const ERROR_FALLBACK = 'This agent stopped responding. Check that it is running, then try again.';

function statusDetail(
  source: SnapshotSource | null,
  control: SourceControl,
  status: AgentStatus
): string | null {
  // A control error outranks a snapshot that still reports an attach: the
  // registry knows the agent cannot serve, and its detail names the reason.
  if (control.status === 'error') {
    return control.detail ?? source?.lastError?.message ?? ERROR_FALLBACK;
  }
  if (!source) {
    if (status === 'notRunning' && control.remoteEnabled)
      return 'Remote control is on, but this agent is not running.';
    return control.detail;
  }
  if (source.lastError?.message) return source.lastError.message;
  if (status === 'notRunning') {
    return control.remoteEnabled
      ? 'Remote control is on, but this agent is not running.'
      : 'Start this agent first.';
  }
  if (status === 'error') return ERROR_FALLBACK;
  return null;
}

function sourceKey(product: string, label: string): string {
  return `${product}\u0000${label}`;
}

/**
 * Product key of the Host-owned transport pseudo-source. Its channels and
 * watches are transport state, not an agent instance, so it is excluded from
 * every agent row and count.
 */
export const HOST_SOURCE_PRODUCT = 'host';

/**
 * Merge the canonical snapshot with the control projection. Control ids are the
 * stable row identity: each control claims at most one snapshot row with the
 * same product + label, and every leftover snapshot row stays distinct instead
 * of sharing a synthetic key. A control the snapshot does not list keeps its
 * control-side status, never falling back to a switch-derived guess.
 */
export function mergeAgents(snapshot: RuntimeSnapshot | null, controls: SourceControl[]): Agent[] {
  // The runtime snapshot carries an explicit pseudo-source for Host-owned
  // transport channels and watches. It is not an agent, so it never becomes a
  // row or changes the agent counts.
  const snapshotSources = (snapshot?.sources ?? []).filter(
    (source) => source.product !== HOST_SOURCE_PRODUCT
  );
  const unclaimed = new Map<string, SnapshotSource[]>();
  for (const source of snapshotSources) {
    const key = sourceKey(source.product, source.label);
    const bucket = unclaimed.get(key);
    if (bucket) bucket.push(source);
    else unclaimed.set(key, [source]);
  }
  const agents: Agent[] = [];

  for (const control of controls) {
    const bucket = unclaimed.get(sourceKey(control.product, control.label));
    const source = bucket?.shift() ?? null;
    const declared = controlStatus(control);
    // DSH control rows report whether the latest discovery found an App Server.
    const dshOffline =
      control.product.toLowerCase() === 'dsh' &&
      control.status === 'notRunning' &&
      !control.appServer?.runningVersion;
    const status: AgentStatus = control.conflict
      ? 'conflict'
      : control.status === 'error'
        ? 'error'
        : dshOffline
          ? 'notRunning'
          : control.product === 'codex' &&
              control.status === 'off' &&
              ((control.readOnly && control.canToggle) || source?.state === 'offline')
            ? 'available'
            : source
              ? runtimeStatus(source, control.remoteEnabled)
              : (declared ?? (control.canToggle ? 'notConnected' : 'notAvailable'));
    agents.push({
      id: control.id,
      product: control.product,
      label: control.label,
      remoteEnabled: control.remoteEnabled,
      canToggle: control.canToggle,
      ...(control.readOnly ? { readOnly: true } : {}),
      capabilities: [...control.capabilities],
      status,
      detail:
        status === 'conflict'
          ? 'More than one process is using this profile. Close one to resume remote access.'
          : statusDetail(source, control, status),
      runtime: source,
      agentId: control.agentId,
      profile: control.profile,
      clients: control.clients,
      appServer: control.appServer
    });
  }

  // Snapshot-only rows cannot be toggled from this window without a control id,
  // but they must still be reported. The snapshot carries no stable id, so the
  // synthesized key is made unique; two same-label rows are two agents.
  const usedIds = new Set(agents.map((agent) => agent.id));
  const duplicateCounts = new Map<string, number>();
  for (const bucket of unclaimed.values()) {
    for (const source of bucket) {
      const base = `runtime:${source.product}:${source.label}`;
      let id = base;
      let suffix = duplicateCounts.get(base) ?? 0;
      while (usedIds.has(id)) {
        suffix += 1;
        id = `${base}#${suffix}`;
      }
      duplicateCounts.set(base, suffix);
      usedIds.add(id);
      agents.push({
        id,
        product: source.product,
        label: source.label,
        remoteEnabled: false,
        canToggle: false,
        capabilities: [],
        status: runtimeStatus(source, false),
        detail: source.lastError?.message ?? null,
        runtime: source,
        agentId: null,
        profile: null,
        clients: 0,
        appServer: null
      });
    }
  }

  return sortAgents(agents);
}

export function agentStatusLabel(status: AgentStatus): string {
  switch (status) {
    case 'conflict':
      return 'Conflict';
    case 'identityUnstable':
      return 'Identity needs setup';
    case 'ready':
      return 'Ready';
    case 'available':
      return 'Available';
    case 'connecting':
      return 'Connecting';
    case 'reconnecting':
      return 'Reconnecting';
    case 'notRunning':
      return 'Not running';
    case 'error':
      return 'Error';
    case 'notConnected':
      return 'Not connected';
    default:
      return 'Not available';
  }
}

export function agentStatusTone(status: AgentStatus): Tone {
  switch (status) {
    case 'ready':
      return 'success';
    case 'available':
      return 'info';
    case 'connecting':
    case 'reconnecting':
    case 'notConnected':
    case 'identityUnstable':
      return 'warning';
    case 'conflict':
    case 'error':
      return 'danger';
    default:
      return 'neutral';
  }
}

/** Offline and unavailable agents stay behind the inactive toggle. */
export function isAgentActive(agent: Agent): boolean {
  return (
    agent.appServer !== null || (agent.status !== 'notRunning' && agent.status !== 'notAvailable')
  );
}

function agentRank(status: AgentStatus): number {
  switch (status) {
    case 'ready':
      return 0;
    case 'available':
      return 1;
    case 'notConnected':
      return 2;
    case 'connecting':
      return 3;
    case 'reconnecting':
      return 4;
    case 'error':
      return 5;
    case 'notRunning':
      return 6;
    default:
      return 7;
  }
}

/** Running agents first, then anything that needs the owner's attention. */
function appServerRank(appServer: Agent['appServer']): number {
  if (appServer?.runningVersion) return 0;
  return appServer?.state === 'missing' ? 2 : 1;
}

export function sortAgents(agents: Agent[]): Agent[] {
  return [...agents].sort(
    (left, right) =>
      appServerRank(left.appServer) - appServerRank(right.appServer) ||
      agentRank(left.status) - agentRank(right.status) ||
      left.label.localeCompare(right.label)
  );
}

export function canToggleAgent(agent: Agent): boolean {
  return agent.canToggle;
}

/** Largest timestamp a JavaScript Date can represent without becoming invalid. */
const MAX_DATE_MS = 8_640_000_000_000_000;

/** Accept a timestamp only when it can be formatted without inventing a date. */
function validTimeMs(value: number | null | undefined): number | null {
  const ms = Number(value);
  if (!Number.isFinite(ms) || ms <= 0 || ms > MAX_DATE_MS) return null;
  return Math.trunc(ms);
}

/** Runtime snapshot seconds since start, when the runtime sampled it. */
export function snapshotUptimeSeconds(snapshot: RuntimeSnapshot | null): number | null {
  const generatedAt = validTimeMs(snapshot?.generatedAtUnixMs);
  const startedAt = validTimeMs(snapshot?.startedAtUnixMs);
  if (generatedAt === null || startedAt === null || generatedAt < startedAt) return null;
  return Math.floor((generatedAt - startedAt) / 1000);
}

export function formatUptime(seconds: number | null): string {
  if (seconds === null || !Number.isFinite(seconds) || seconds < 0) return 'Not reported';
  const total = Math.floor(seconds);
  if (total < 60) return `${total}s`;
  const minutes = Math.floor(total / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) {
    const rest = minutes % 60;
    return rest ? `${hours}h ${rest}m` : `${hours}h`;
  }
  const days = Math.floor(hours / 24);
  return `${days}d ${hours % 24}h`;
}

export function openChannelCount(snapshot: RuntimeSnapshot | null): number {
  return snapshot?.channels.filter((channel) => channel.state === 'open').length ?? 0;
}

export function activeWatchCount(snapshot: RuntimeSnapshot | null): number {
  return snapshot?.watches.filter((watch) => watch.state === 'active').length ?? 0;
}

export function cloudStatusLabel(state: CloudState): string {
  switch (state) {
    case 'ready':
      return 'Connected';
    case 'connecting':
      return 'Connecting';
    case 'degraded':
      return 'Degraded';
    case 'stopped':
      return 'Stopped';
    default:
      return 'Off';
  }
}

export function cloudStatusTone(state: CloudState): Tone {
  switch (state) {
    case 'ready':
      return 'success';
    case 'connecting':
      return 'info';
    case 'degraded':
      return 'warning';
    case 'stopped':
      return 'danger';
    default:
      return 'neutral';
  }
}

/**
 * Cloud state comes from the runtime snapshot; mode, enrollment and restart are
 * configuration from the service settings projection.
 */
export function remoteAccessState(
  cloud: CloudState,
  mode: ServiceMode | null,
  enrolled: boolean,
  restartRequired: boolean
): RemoteAccessState {
  if (mode === null) return 'off';
  if (mode === 'cloud' && !enrolled) return 'setup';
  // Configuration that needs a restart outranks both a stale ready runtime and
  // a link the old process already stopped: the saved choice is not live yet.
  if (restartRequired) return 'restart';
  if (cloud === 'stopped') return 'error';
  if (cloud === 'ready') return 'on';
  if (cloud === 'connecting') return 'connecting';
  if (cloud === 'degraded') return 'degraded';
  // A Cloud selection that reports disabled is a mismatch, not a working
  // connection: the saved choice says Cloud but the runtime never started the
  // relay. Never fall through to On.
  if (mode === 'cloud') return 'error';
  return 'on';
}

export function remoteAccessLabel(state: RemoteAccessState): string {
  if (state === 'on') return 'On';
  if (state === 'off') return 'Off';
  if (state === 'setup') return 'Setup needed';
  if (state === 'restart') return 'Restart needed';
  if (state === 'connecting') return 'Connecting';
  if (state === 'degraded') return 'Degraded';
  return 'Error';
}

export function remoteAccessTone(state: RemoteAccessState): Tone {
  if (state === 'on') return 'success';
  if (state === 'setup' || state === 'restart' || state === 'degraded') return 'warning';
  if (state === 'connecting') return 'info';
  if (state === 'error') return 'danger';
  return 'neutral';
}

/** Short, user-facing description of one diagnostic record's layer. */
export function errorLayerLabel(layer: RecentError['layer']): string {
  switch (layer) {
    case 'runtime':
      return 'Runtime';
    case 'store':
      return 'Storage';
    case 'cloud':
      return 'Cloud';
    case 'adapter':
      return 'Agent';
    case 'router':
      return 'Routing';
    case 'transport':
      return 'Relay';
    case 'health':
      return 'Diagnostics';
    case 'observe':
      return 'Observation';
    default:
      return 'Other';
  }
}

export function formatErrorTime(atUnixMs: number): string {
  const ms = validTimeMs(atUnixMs);
  if (ms === null) return 'Not reported';
  return new Intl.DateTimeFormat(undefined, {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit'
  }).format(new Date(ms));
}

const PLAIN_REPLACEMENTS: Array<[RegExp, string]> = [
  [/\bDSH plugin\b/gi, 'DSH support'],
  [/\bplugins?\b/gi, 'support'],
  [/\battach(?:ed|ment|ing|es)?\b/gi, 'connect'],
  [/\binstall(?:ed|ing|s)?\b/gi, 'set up'],
  [/\bsources?\b/gi, 'agents'],
  [/\binstances?\b/gi, 'agents'],
  [/\benrol(?:l(?:ed|ing|ment))?\b/gi, 'set up'],
  [/\blive\b/gi, 'running'],
  [/\bchecked\b/gi, 'on'],
  [/\bshared\b/gi, 'on'],
  [/\bauthority\b/gi, 'account'],
  [/\bprotocol\b/gi, 'connection']
];

/**
 * Backend details are usually short sentences, but they occasionally carry
 * internal vocabulary. This keeps the visible copy in the owner's language.
 */
export function plainDetail(value: string | null | undefined, limit = 180): string {
  const text = safeText(value, limit);
  if (!text) return '';
  if (/approval[_ -]?pending/i.test(text)) {
    return 'Cloud approval is still pending. Finish it in the browser, then retry.';
  }
  if (/not available for this hub build/i.test(text)) {
    return 'Cloud setup is not available in this Hub build. Update WhaleRein Hub, then try again.';
  }
  if (/cloud .*is selected, but this hub is not enrolled yet/i.test(text)) {
    return 'Cloud is selected, but this Mac is not connected yet. Turn on remote access to finish setup.';
  }
  let result = text;
  for (const [pattern, replacement] of PLAIN_REPLACEMENTS)
    result = result.replace(pattern, replacement);
  return result;
}

function sentenceCount(text: string): number {
  return (text.match(/[^.!?]+[.!?]+/g) ?? []).length;
}

/** Errors stay within two sentences and always name a next action. */
export function withNextAction(value: string, fallback = 'Try again.'): string {
  const detail = plainDetail(value);
  if (!detail) return fallback;
  const text = /[.!?]$/.test(detail) ? detail : `${detail}.`;
  const capitalized = text.charAt(0).toUpperCase() + text.slice(1);
  if (sentenceCount(capitalized) >= 2) return capitalized;
  if (
    /\b(try again|retry|restart|reopen|check|open|finish|contact|update|wait|refresh)\b/i.test(
      capitalized
    )
  )
    return capitalized;
  return `${capitalized} ${fallback}`;
}

export function pairingLabel(state: PairingState): {
  label: string;
  tone: Tone;
} {
  if (state === 'waiting') return { label: 'Pending', tone: 'warning' };
  if (state === 'paired') return { label: 'Approved', tone: 'success' };
  if (state === 'expired') return { label: 'Expired', tone: 'warning' };
  if (state === 'error') return { label: 'Error', tone: 'danger' };
  return { label: 'Idle', tone: 'neutral' };
}

export function formatFingerprint(fingerprint: string): string {
  const compact = fingerprint.replace(/[\s:]/g, '');
  if (/^[0-9a-f]{8,64}$/i.test(compact)) {
    return (compact.match(/.{1,4}/g) ?? [compact]).join(' ');
  }
  return fingerprint;
}

export function formatInvitation(invitation: string): string {
  const compact = invitation.replace(/\s+/g, '');
  if (compact.length > 32 || !/^[A-Za-z0-9-]+$/.test(compact)) return invitation;
  if (compact.includes('-')) return compact.toUpperCase();
  const groups = compact.match(/.{1,4}/g);
  return groups ? groups.join('-') : compact;
}

/**
 * The Host may return a short code or a pairing link. Both are owner-facing
 * pairing material and are rendered in full, but only in this window; the
 * native QR surface carries the same value. Nothing is logged.
 */
export function invitationDisplay(invitation: string): { text: string; isLink: boolean } {
  const value = invitation.trim();
  if (!value) return { text: 'Not reported', isLink: false };
  return {
    text: formatInvitation(value),
    isLink: /^[a-z][a-z0-9+.-]*:\/\//i.test(value)
  };
}

export function formatExpiry(expiresAtUnixMs: number | null): string {
  const ms = validTimeMs(expiresAtUnixMs);
  if (ms === null) return 'No expiry reported';
  return new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' }).format(
    new Date(ms)
  );
}
