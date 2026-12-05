package routeproof

import (
	"crypto/ed25519"
	"crypto/rand"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

func TestCanonicalAndVerify(t *testing.T) {
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	noise := testfixture.PQKey(public)
	now := time.UnixMilli(1760000000000).UTC()
	summary := Summary{AuthorityID: "authority", AtUnixMs: now.UnixMilli()}
	canonical := Canonical("svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary)
	if !strings.Contains(canonical, "|9|") || !strings.HasSuffix(canonical, "|1760000000000") {
		t.Fatalf("canonical = %q", canonical)
	}
	signature := testfixture.Sign(private, []byte(canonical))
	if !Verify(public, "svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("valid proof rejected")
	}
	if Verify(public, "svc", "env", "host", "other", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("proof did not bind the node")
	}
	if VerifyClosing(public, "svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("ordinary readiness could be replayed as a close")
	}
	closing := testfixture.Sign(private, []byte(canonical+"|closing"))
	if !VerifyClosing(public, "svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary, closing) {
		t.Fatal("signed close was rejected")
	}
	if Verify(nil, "svc", "env", "host", "node", "inc", "challenge", 9, noise, now, summary, signature) {
		t.Fatal("empty key accepted")
	}
	if Verify(public, "svc", "env", "host", "node", "inc", "challenge", 0, noise, now, summary, signature) {
		t.Fatal("zero generation accepted")
	}
}

func TestCanonicalSummaryEscapesDisplayAndAuthorityDelimiters(t *testing.T) {
	summary := Summary{
		AuthorityID: "scope|delimited", DisplayName: "A|B", AgentCount: 2, ConnectedClients: 1, AtUnixMs: 400,
	}
	stamp := time.UnixMilli(401)
	got := Canonical("service", "env", "host", "node", "incarnation", "challenge", 2, make([]byte, 32), stamp, summary)
	const want = "whalerein/v1/host-route|attach|service|env|host|node|incarnation|challenge|2|AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA|401|c2NvcGV8ZGVsaW1pdGVk|QXxC|2|1|400"
	if got != want || !summary.Valid() {
		t.Fatalf("canonical = %q", got)
	}
	summary.DisplayName = "A\nB"
	if summary.Valid() {
		t.Fatal("unbounded display text accepted")
	}
}

func TestSummaryBoundsAndFreshness(t *testing.T) {
	now := time.Unix(600, 0)
	for _, invalid := range []Summary{
		{AtUnixMs: 1},
		{AuthorityID: "scope", AtUnixMs: 0},
		{AuthorityID: strings.Repeat("x", 257), AtUnixMs: 1},
		{AuthorityID: "scope", DisplayName: strings.Repeat("x", 65), AtUnixMs: 1},
		{AuthorityID: "scope", DisplayName: string([]byte{0xff}), AtUnixMs: 1},
	} {
		if invalid.Valid() {
			t.Fatal("invalid signed summary was accepted")
		}
	}
	if !Stale(time.Time{}, now, time.Second) || Stale(now.Add(-2*time.Second), now, time.Second) ||
		!Stale(now.Add(-3*time.Second), now, time.Second) ||
		!Stale(now.Add(-121*time.Second), now, time.Minute*5) {
		t.Fatal("observer freshness boundary changed")
	}
}
