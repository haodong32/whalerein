import type {
  EnrollResult,
  EnrollStep,
  EnrollStepId,
  EnrollStepStatus,
  ServiceSettings
} from './bridge.types';

/**
 * Display helpers shared by the Standalone journey only. Cloud windows must not
 * import this module: the two service profiles are isolated by design.
 */

export type EnrollStepTone = 'neutral' | 'success' | 'danger';

export interface EnrollStepView {
  id: EnrollStepId;
  label: string;
  status: EnrollStepStatus | 'pending';
  statusLabel: string;
  code: string | null;
  message: string;
  /** Actionable, human guidance for a failed step; empty for other statuses. */
  hint: string;
  tone: EnrollStepTone;
}

const STEP_ORDER: EnrollStepId[] = ['transport', 'token', 'ws'];

const STEP_LABELS: Record<EnrollStepId, string> = {
  transport: 'Check the server address and TLS certificate',
  token: 'Redeem the one-time Host enrollment code',
  ws: 'Test the WebSocket relay channel'
};

const STEP_STATUS: Record<EnrollStepStatus, { label: string; tone: EnrollStepTone }> = {
  ok: { label: 'Passed', tone: 'success' },
  failed: { label: 'Failed', tone: 'danger' },
  skipped: { label: 'Not run', tone: 'neutral' }
};

/**
 * Each failure class gets its own next step. A generic "configuration error"
 * is exactly what the redesign removes, so unknown codes still say what to do.
 */
const FAILURE_HINTS: Record<string, string> = {
  tls_untrusted:
    'This computer does not trust the server certificate. Import the self-signed CA certificate (PEM), or use Caddy or Tailscale for a trusted HTTPS certificate.',
  token_expired:
    'The enrollment code expired. Generate a new one on the server with whalerein-access enroll-host.',
  token_used:
    'The enrollment code was already used. Generate a new one on the server with whalerein-access enroll-host.',
  token_invalid:
    'The enrollment code is not recognized. Paste the complete code printed by whalerein-access enroll-host.',
  rate_limited:
    'The server is rate limiting enrollment attempts from this address. Wait a minute, then try again.',
  ws_upgrade_failed:
    'The server answered HTTP, but the WebSocket handshake failed. Check that your reverse proxy (Nginx or Caddy) forwards the Upgrade and Connection headers.',
  lan_timeout:
    'The server did not answer in time. If it is on your local network, check the address and that this computer and the server share the same network.',
  connect_timeout:
    'The server did not answer in time. If it is on your local network, check the address and that this computer and the server share the same network.',
  host_offline: 'The target computer is offline. Start WhaleRein Hub on it, then try again.',
  insecure_downgrade:
    'This Hub is already bound to an HTTPS server. A plain HTTP address for the same host is refused so the connection is never silently downgraded.'
};

const GENERIC_FAILURE_HINT =
  'Check the enrollment code and the server address, then try again. Server logs may name the rejected request.';

export const INSECURE_HTTP_WARNING =
  'This server does not use HTTPS. Message contents stay end-to-end encrypted, but the enrollment code and device credentials are not protected in transit. Continue only on a trusted local network or VPN.';

export const LEGACY_RELAY_HINT =
  'This Hub was configured with an older relay address. That configuration is no longer supported. Re-enroll the Hub with a new enrollment code from your server.';

export const CA_HINT =
  'Only needed for a self-signed HTTPS certificate. Public HTTPS servers (Caddy, Tailscale) work without one.';

export const DISPLAY_NAME_MAX_BYTES = 64;
export const CA_PEM_LIMIT_BYTES = 256 * 1024;

/**
 * Unicode White_Space as Rust's `split_whitespace` classifies it. JavaScript's
 * `\s` differs in both directions (it matches U+FEFF but not U+0085), so the
 * explicit set keeps the window and `normalize_display_name` in agreement.
 */
const UNICODE_WHITESPACE_RUN =
  /[\t\n\v\f\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]+/g;
/** Cc category, matching Rust's `char::is_control` after whitespace splitting. */
const CONTROL_CHARACTERS = /[\u0000-\u001f\u007f-\u009f]/;

export function enrollmentFailureHint(code: string | null): string {
  return (code && FAILURE_HINTS[code]) || GENERIC_FAILURE_HINT;
}

/** Order the backend's diagnostic steps into the three fixed cards. */
export function enrollStepViews(steps: EnrollStep[]): EnrollStepView[] {
  return STEP_ORDER.map((id) => {
    const step = steps.find((candidate) => candidate.id === id);
    if (!step) {
      return {
        id,
        label: STEP_LABELS[id],
        status: 'pending' as const,
        statusLabel: 'Waiting',
        code: null,
        message: '',
        hint: '',
        tone: 'neutral' as const
      };
    }
    const status = STEP_STATUS[step.status];
    return {
      id,
      label: STEP_LABELS[id],
      status: step.status,
      statusLabel: status.label,
      code: step.code,
      message: step.message,
      hint: step.status === 'failed' ? enrollmentFailureHint(step.code) : '',
      tone: status.tone
    };
  });
}

export function enrollSucceeded(result: EnrollResult): boolean {
  return result.server !== null;
}

/** The server named in owner-facing copy: origin for transport, else display name. */
export function serverOrigin(settings: ServiceSettings): string {
  return settings.standalone?.accessOrigin ?? '';
}

export function serverDisplayName(settings: ServiceSettings): string {
  return settings.standalone?.displayName ?? settings.hostName ?? 'WhaleRein Hub';
}

/** True when a self-hosted server is enrolled and its configuration loaded. */
export function serverConfigured(settings: ServiceSettings): boolean {
  return settings.mode === 'standalone' && settings.standalone !== null && !settings.error;
}

export function normalizeDisplayName(value: string): string | null {
  // Mirror `service::normalize_display_name`: collapse Unicode whitespace to
  // single spaces, enforce the canonical 64-byte UTF-8 limit shared with the
  // peer directory, and reject control characters including C1 controls.
  const name = value.split(UNICODE_WHITESPACE_RUN).filter(Boolean).join(' ');
  if (!name || new TextEncoder().encode(name).length > DISPLAY_NAME_MAX_BYTES) return null;
  if (CONTROL_CHARACTERS.test(name)) return null;
  return name;
}

/** Client-side pre-check so a bad PEM never leaves the WebView. */
export function validCaPem(value: string): boolean {
  const text = value.trim();
  if (!text || new TextEncoder().encode(text).length > CA_PEM_LIMIT_BYTES) return false;
  if (!text.includes('-----BEGIN CERTIFICATE-----')) return false;
  if (!text.includes('-----END CERTIFICATE-----')) return false;
  return !/[\u0000-\u0008\u000b\u000c\u000e-\u001f]/.test(text);
}

/**
 * Compose the URI consumed by `enroll_standalone_server` from the manual
 * URL/token fields. The token is only ever held in memory and in this
 * one-shot string; it is never rendered or recorded.
 */
export function composeEnrollUri(accessUrl: string, token: string): string {
  return `whalerein://enroll?v=1&access=${encodeURIComponent(
    accessUrl.trim()
  )}&token=${encodeURIComponent(token.trim())}`;
}
