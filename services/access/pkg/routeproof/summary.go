// Package routeproof implements the Go side of the signed Host readiness wire contract.
package routeproof

import (
	"encoding/base64"
	"fmt"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"time"
	"unicode"
	"unicode/utf8"
)

// Summary is the Host-owned directory metadata covered by a readiness signature.
type Summary struct {
	AuthorityID      string
	DisplayName      string
	AgentCount       uint32
	ConnectedClients uint32
	AtUnixMs         int64
}

// Valid checks display and clock input independently of the signature.
func (s Summary) Valid() bool {
	if s.AuthorityID == "" || len(s.AuthorityID) > 256 || s.AtUnixMs <= 0 ||
		len(s.DisplayName) > 64 || !utf8.ValidString(s.DisplayName) ||
		!utf8.ValidString(s.AuthorityID) {
		return false
	}
	for _, field := range []string{s.AuthorityID, s.DisplayName} {
		for _, ch := range field {
			if unicode.IsControl(ch) {
				return false
			}
		}
	}
	return true
}

// Canonical renders one readiness proof. Field order and separators are fixed.
// Standalone Hosts use a zero generation and an empty managed route tuple.
func Canonical(service, environment, hostID, nodeID, incarnation, challenge string, generation uint64, pqKey []byte, signedAt time.Time, summary Summary) string {
	encode := base64.RawURLEncoding.EncodeToString
	return fmt.Sprintf("whalerein/v1/host-route|attach|%s|%s|%s|%s|%s|%s|%d|%s|%d|%s|%s|%d|%d|%d",
		service, environment, hostID, nodeID, incarnation, challenge, generation, encode(pqKey), signedAt.UnixMilli(),
		encode([]byte(summary.AuthorityID)), encode([]byte(summary.DisplayName)), summary.AgentCount, summary.ConnectedClients, summary.AtUnixMs)
}

// Verify checks both signatures over the exact readiness tuple.
func Verify(signingKey []byte, service, environment, hostID, nodeID, incarnation, challenge string, generation uint64, pqKey []byte, signedAt time.Time, summary Summary, signature []byte) bool {
	return summary.Valid() && identity.Verify(identity.PublicKey(signingKey, pqKey),
		[]byte(Canonical(service, environment, hostID, nodeID, incarnation, challenge, generation, pqKey, signedAt, summary)), signature)
}

// VerifyClosing authenticates a readiness proof's graceful-close intent.
func VerifyClosing(signingKey []byte, service, environment, hostID, nodeID, incarnation, challenge string, generation uint64, pqKey []byte, signedAt time.Time, summary Summary, signature []byte) bool {
	message := Canonical(service, environment, hostID, nodeID, incarnation, challenge, generation, pqKey, signedAt, summary) + "|closing"
	return summary.Valid() && identity.Verify(identity.PublicKey(signingKey, pqKey), []byte(message), signature)
}

// DefaultHeartbeat is the expected Host summary publication interval used to
// decide whether an observed summary is stale.
const DefaultHeartbeat = 10 * time.Second

// Stale computes freshness using the observer's clock.
func Stale(observedAt, now time.Time, heartbeat time.Duration) bool {
	return observedAt.IsZero() || now.Sub(observedAt) > min(2*heartbeat, 120*time.Second)
}
