import {
  safeText,
  type CloudEnvironment,
  type PairingState,
  type ServiceMode,
  type Source,
  type SourceStatus
} from './bridge';

export type Tone = 'neutral' | 'info' | 'success' | 'warning' | 'danger';
export type RemoteAccessState = 'on' | 'off' | 'setup' | 'restart' | 'error';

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

/** Short, user-facing status text for one agent row. */
export function sourceStatusLabel(status: SourceStatus): string {
  switch (status) {
    case 'ready':
      return 'Ready';
    case 'off':
      return 'Available';
    case 'notRunning':
      return 'Not running';
    case 'needsSetup':
      return 'Setup needed';
    case 'needsRestart':
      return 'Restart needed';
    case 'unsupported':
      return 'Not supported';
    default:
      return 'Error';
  }
}

export function sourceStatusTone(status: SourceStatus): Tone {
  switch (status) {
    case 'ready':
      return 'success';
    case 'off':
      return 'info';
    case 'needsSetup':
    case 'needsRestart':
      return 'warning';
    case 'error':
      return 'danger';
    default:
      return 'neutral';
  }
}

/** Offline and unsupported agents stay behind the inactive toggle. */
export function isSourceActive(status: SourceStatus): boolean {
  return status !== 'notRunning' && status !== 'unsupported';
}

function sourceRank(status: SourceStatus): number {
  switch (status) {
    case 'ready':
      return 0;
    case 'off':
      return 1;
    case 'needsSetup':
      return 2;
    case 'needsRestart':
      return 3;
    case 'error':
      return 4;
    case 'notRunning':
      return 5;
    default:
      return 6;
  }
}

/** Running agents first, then anything that needs the owner's attention. */
export function sortSources(sources: Source[]): Source[] {
  return [...sources].sort(
    (left, right) =>
      sourceRank(left.status) - sourceRank(right.status) || left.label.localeCompare(right.label)
  );
}

export function canToggleSource(source: Source): boolean {
  return source.canToggle;
}

export function remoteAccessState(
  mode: ServiceMode | null,
  enrolled: boolean,
  available: boolean,
  restartRequired: boolean
): RemoteAccessState {
  if (!available) return 'error';
  if (mode === null) return 'off';
  if (mode === 'cloud' && !enrolled) return 'setup';
  if (restartRequired) return 'restart';
  return 'on';
}

export function remoteAccessLabel(state: RemoteAccessState): string {
  if (state === 'on') return 'On';
  if (state === 'off') return 'Off';
  if (state === 'setup') return 'Setup needed';
  if (state === 'restart') return 'Restart needed';
  return 'Error';
}

export function remoteAccessTone(state: RemoteAccessState): Tone {
  if (state === 'on') return 'success';
  if (state === 'setup' || state === 'restart') return 'warning';
  if (state === 'error') return 'danger';
  return 'neutral';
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
  if (!expiresAtUnixMs) return 'No expiry reported';
  return new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' }).format(
    new Date(expiresAtUnixMs)
  );
}
