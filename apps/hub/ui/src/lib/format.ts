import type {
  Availability,
  CloudEnvironment,
  InstallState,
  PairingState,
  ServiceMode,
  Source
} from './bridge';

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

export function isCodexSource(source: Pick<Source, 'product'>): boolean {
  return source.product.trim().toLowerCase() === 'codex';
}

export function isDshSource(source: Pick<Source, 'product'>): boolean {
  return source.product.trim().toLowerCase().includes('dsh');
}

/**
 * Live rows are the default. A running DSH server whose thin plugin is not
 * installed stays visible so the UI can explain the missing plugin, and an
 * unavailable Codex installation keeps its hint instead of disappearing.
 * Everything else waits behind "Show inactive".
 */
export function isVisibleByDefault(source: Source): boolean {
  if (source.live) return true;
  if (source.install === 'installedWithoutPlugin') return true;
  // A running DSH profile stays visible after its plugin is installed so the
  // owner can see the restart hint and attach once the bridge announces.
  if (isDshSource(source) && source.install === 'installed' && Boolean(source.profile)) return true;
  return isCodexSource(source) && source.install !== 'installed';
}

export function availabilityLabel(availability: Availability): {
  label: string;
  tone: 'neutral' | 'info' | 'success' | 'warning' | 'danger';
} {
  if (availability === 'online') return { label: 'Online', tone: 'success' };
  if (availability === 'stale') return { label: 'Stale', tone: 'warning' };
  return { label: 'Offline', tone: 'neutral' };
}

export function installLabel(install: InstallState): {
  label: string;
  tone: 'neutral' | 'info' | 'success' | 'warning' | 'danger';
} {
  if (install === 'installed') return { label: 'Installed', tone: 'info' };
  if (install === 'installedWithoutPlugin') return { label: 'Needs DSH plugin', tone: 'warning' };
  if (install === 'notInstalled') return { label: 'Not installed', tone: 'neutral' };
  return { label: 'Unsupported', tone: 'danger' };
}

export function pairingLabel(state: PairingState): {
  label: string;
  tone: 'neutral' | 'info' | 'success' | 'warning' | 'danger';
} {
  if (state === 'waiting') return { label: 'Pending', tone: 'warning' };
  if (state === 'paired') return { label: 'Approved', tone: 'success' };
  if (state === 'expired') return { label: 'Expired', tone: 'warning' };
  if (state === 'error') return { label: 'Error', tone: 'danger' };
  return { label: 'Idle', tone: 'neutral' };
}

export function prettyCapability(capability: string): string {
  const words = capability.replace(/[-_]/g, ' ');
  return words.charAt(0).toUpperCase() + words.slice(1);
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
