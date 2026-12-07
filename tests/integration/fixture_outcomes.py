"""Allowlisted fixture diagnostics without subprocess output."""

CLI_CODES = frozenset({
    "approval_expired", "channel_replaced", "conflict", "expired", "forbidden",
    "host_offline", "internal", "invalid_argument", "not_found", "not_paired",
    "pairing_committed_unavailable", "pairing_committed_unconfirmed", "pairing_fenced",
    "payload_too_large", "protocol_version_incompatible", "revoked", "revocations_pending",
    "security", "timeout", "unauthorized", "unavailable", "unknown", "unsupported_capability",
})
BROWSER_STAGES = frozenset({
    "launch", "web-ready", "app-server-owner-boundary", "session-open",
    "native-prompt", "local-approval", "remote-settlement",
})


PAIRING_PHASES = {
    "PAIRING_PHASE_HELLO": "hello", "PAIRING_PHASE_FINISH": "finish", "PAIRING_PHASE_STATUS": "status",
}


class FixtureOutcomeError(AssertionError):
    def __init__(self, surface, outcome, *, pairing_stages=()):
        allowed = {"cli": CLI_CODES, "browser": BROWSER_STAGES}[surface]
        detail = outcome if isinstance(outcome, str) and outcome in allowed else "unclassified"
        self.outcome = detail
        stages = ", ".join(
            f"{PAIRING_PHASES[phase]}={status}"
            for phase, status in pairing_stages
            if phase in PAIRING_PHASES and type(status) is int and 100 <= status <= 599
        )
        summary = f"{surface} fixture failed ({detail})"
        super().__init__(f"{summary}, pairing HTTP stages: {stages}" if stages else summary)
