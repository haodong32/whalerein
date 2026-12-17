package external

import (
	"strings"
	"testing"
	"time"
)

func TestSessionPermitIdentifierBoundsMatchSharedContract(t *testing.T) {
	signer := newIssuer(t, "region-key", issued.Add(-time.Hour), issued.Add(time.Hour))
	trust := trustFor(signer)
	trust.SessionEnvironment = "local"
	trust.SessionAuthorityRevision = "rev-1"
	service := &Service{trust: trust, now: func() time.Time { return issued }}

	for _, tc := range []struct {
		name      string
		sessionID string
		deviceID  string
		valid     bool
	}{
		{"punctuated IDs", "session@1", "device=1", true},
		{"unicode session", "sessü", "device-1", true},
		{"512-byte session", strings.Repeat("s", 512), "device-1", true},
		{"200-byte device", "session-1", strings.Repeat("d", 200), true},
		{"session delimiter", "session|1", "device-1", false},
		{"513-byte session", strings.Repeat("s", 513), "device-1", false},
		{"device delimiter", "session-1", "device|1", false},
		{"201-byte device", "session-1", strings.Repeat("d", 201), false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			token, _ := signedSessionPermit(t, signer, trust, signedSessionPermitClaims{
				SessionID: tc.sessionID, DeviceID: tc.deviceID,
			})
			_, err := service.VerifySessionPermit(token, issued)
			if tc.valid && err != nil {
				t.Fatalf("valid permit rejected: %v", err)
			}
			if !tc.valid && err == nil {
				t.Fatal("invalid identifier accepted")
			}
		})
	}
}
