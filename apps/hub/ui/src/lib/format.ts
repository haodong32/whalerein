import type { Availability, InstallState, PairingState } from './bridge';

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
  if (install === 'installedWithoutPlugin') return { label: 'Plugin missing', tone: 'warning' };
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
