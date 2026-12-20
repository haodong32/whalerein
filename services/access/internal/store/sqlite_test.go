package store_test

import (
	"bytes"
	"context"
	"crypto/sha256"
	"errors"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"path/filepath"
	"testing"

	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

func openSQLite(t *testing.T) (*store.Store, context.Context) {
	t.Helper()
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	data, err := store.Open(ctx, path)
	if err != nil {
		t.Fatalf("open sqlite: %v", err)
	}
	t.Cleanup(data.Close)
	if err := data.Migrate(ctx); err != nil {
		t.Fatalf("migrate sqlite: %v", err)
	}
	return data, ctx
}

func TestSQLiteFreshInstallAndIdempotentMigration(t *testing.T) {
	data, ctx := openSQLite(t)
	if err := data.Migrate(ctx); err != nil {
		t.Fatalf("second migrate: %v", err)
	}
	if _, err := data.EnsureHost(ctx, "host"); err != nil {
		t.Fatalf("ensure host: %v", err)
	}
	if _, err := data.EnsureHost(ctx, "host"); err != nil {
		t.Fatalf("ensure host twice: %v", err)
	}
	host, err := data.GetHost(ctx, "host")
	if err != nil {
		t.Fatalf("get host: %v", err)
	}
	if host.HostID != "host" || host.CreatedAt.IsZero() {
		t.Fatalf("unexpected host: %#v", host)
	}
}

func TestSQLiteRequestRoundTripPreservesTimestampsAndBytes(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("auth"), now); err != nil {
		t.Fatal(err)
	}
	digest := make([]byte, 32)
	for i := range digest {
		digest[i] = byte(i)
	}
	request := store.Request{
		RequestID: "request-1", HostID: "host", DeviceID: "device",
		CommandID: "command-1", PayloadDigest: digest, Kind: 3,
		ProtocolVersion: 1, RelayVersion: 5, Status: whalereinv1.OnlineStatus_received,
		RequestBody: []byte{1, 2, 3, 0, 255},
		ExpiresAt:   now.Add(time.Hour), TraceID: "trace", CreatedAt: now, UpdatedAt: now,
		Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
	}
	if _, err := data.CreateRequest(ctx, request); err != nil {
		t.Fatalf("create request: %v", err)
	}
	loaded, err := data.GetRequest(ctx, "request-1")
	if err != nil {
		t.Fatalf("get request: %v", err)
	}
	if string(loaded.RequestBody) != string(request.RequestBody) {
		t.Fatalf("body changed: %v", loaded.RequestBody)
	}
	if !loaded.ExpiresAt.Equal(request.ExpiresAt) {
		t.Fatalf("expiry = %s, want %s", loaded.ExpiresAt, request.ExpiresAt)
	}
	if !loaded.CreatedAt.Equal(now) {
		t.Fatalf("created = %s, want %s", loaded.CreatedAt, now)
	}
}

func TestSQLiteRetainsUniqueCommandIdentity(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC()
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("auth2"), now); err != nil {
		t.Fatal(err)
	}
	request := store.Request{
		RequestID: "request-1", HostID: "host", DeviceID: "device",
		CommandID: "same-command", Kind: 3, ProtocolVersion: 1, RelayVersion: 5,
		Status: whalereinv1.OnlineStatus_received, ExpiresAt: now.Add(time.Hour),
		CreatedAt: now, UpdatedAt: now,
		Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
	}
	if _, err := data.CreateRequest(ctx, request); err != nil {
		t.Fatalf("first create: %v", err)
	}
	duplicate := request
	duplicate.RequestID = "request-2"
	outcome, err := data.CreateRequest(ctx, duplicate)
	if err != nil {
		t.Fatalf("duplicate command identity: %v", err)
	}
	if outcome.Created || outcome.Request.RequestID != "request-1" {
		t.Fatalf("duplicate command identity created a second row: %#v", outcome)
	}
}

// openSQLiteAt opens one node-local database at a caller-owned path so a test
// can close and reopen it to prove durable recovery.
func openSQLiteAt(t *testing.T, path string) *store.Store {
	t.Helper()
	data, err := store.Open(context.Background(), path)
	if err != nil {
		t.Fatalf("open sqlite: %v", err)
	}
	if err := data.Migrate(context.Background()); err != nil {
		data.Close()
		t.Fatalf("migrate sqlite: %v", err)
	}
	return data
}

// committedPairingFixture writes the fenced HELLO/FINISH and the COMMIT outbox
// row expected by CommitPairing on the SQLite backend.
func sqliteCommittedPairingFixture(t *testing.T, data *store.Store, ctx context.Context, hostID, deviceID, claimID string, at time.Time) (string, store.PairingOperation, *whalereinv1.HostRequest) {
	t.Helper()
	deviceGeneration, err := data.DeviceGeneration(ctx, deviceID)
	if err != nil {
		t.Fatal(err)
	}
	hostGeneration, err := data.HostGeneration(ctx, hostID, deviceID)
	if err != nil {
		t.Fatal(err)
	}
	publicKey := bytes.Repeat([]byte{3}, 32)
	pq := make([]byte, identity.PQPublicKeySize)
	tokenHash := sha256.Sum256([]byte("fixture invitation " + claimID))
	operation := store.PairingOperation{
		ClaimID: claimID, TokenHash: tokenHash[:],
		HostID: hostID, DeviceID: deviceID,
		HelloHash: bytes.Repeat([]byte{1}, 32), HelloResponse: []byte("fixture"),
		ExpiresAt: at.Add(time.Minute), DeviceGeneration: deviceGeneration, HostGeneration: hostGeneration,
		FinishHash: bytes.Repeat([]byte{2}, 32),
	}
	if err := data.CreatePairingToken(ctx, operation.TokenHash, hostID, at.Add(time.Minute), at); err != nil {
		t.Fatal(err)
	}
	if err := data.SavePairingOperation(ctx, operation); err != nil {
		t.Fatal(err)
	}
	operation.FinishResponse, _ = proto.Marshal(&whalereinv1.PairingClaimResponse{
		ClaimId: claimID, HostId: hostID, DeviceId: deviceID, Phase: whalereinv1.PairingPhase_PAIRING_PHASE_FINISH,
		DevicePublicKey: publicKey, DevicePqPublicKey: pq, ProtocolVersion: 1,
	})
	notice := &whalereinv1.HostRequest{
		RequestId: "fixture-" + claimID, HostId: hostID, DeviceId: deviceID,
		Kind: whalereinv1.RequestKind_REQUEST_KIND_PAIRING_AUTHORIZE, ProtocolVersion: 1,
		ExpiresAtUnixMs: operation.ExpiresAt.UnixMilli(),
	}
	notice.Body, _ = proto.Marshal(&whalereinv1.PairingClaim{
		ClaimId: claimID, DeviceId: deviceID, DevicePublicKey: publicKey, DevicePqPublicKey: pq,
		Phase: whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT, ExpiresAtUnixMs: notice.ExpiresAtUnixMs,
	})
	return identity.Fingerprint(identity.PublicKey(publicKey, pq)), operation, notice
}

// The committed Host grant ID is durable pairing-outcome evidence on the
// runtime SQLite backend. It survives a restart, and a later confirmation
// without a grant never clears it.
func TestSQLitePairingOutcomePersistsHostGrantIDAcrossRestart(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	path := filepath.Join(t.TempDir(), "access.db")
	data := openSQLiteAt(t, path)
	if _, err := data.EnsureHost(ctx, "host"); err != nil {
		t.Fatal(err)
	}
	fingerprint, operation, notice := sqliteCommittedPairingFixture(t, data, ctx, "host", "device", "claim", now)
	if accepted, err := data.CommitPairing(ctx, operation.TokenHash, "host", "device", fingerprint, bytes.Repeat([]byte{4}, 32), now, notice, &operation); err != nil || !accepted {
		t.Fatalf("commit = %v %v", accepted, err)
	}
	confirmed, err := data.ConfirmPairingHost(ctx, "claim", "host", "device", notice.RequestId, "grant_sqlite_persisted", now)
	if err != nil || !confirmed {
		t.Fatalf("confirm = %v %v", confirmed, err)
	}
	outcome, err := data.PairingOutcome(ctx, "claim", "device")
	if err != nil || !outcome.HostConfirmed || outcome.GrantID != "grant_sqlite_persisted" {
		t.Fatalf("outcome = %#v err = %v", outcome, err)
	}

	// A later confirmation that does not name a grant must not clear the value.
	if confirmed, err := data.ConfirmPairingHost(ctx, "claim", "host", "device", notice.RequestId, "", now); err != nil || !confirmed {
		t.Fatalf("repeat confirm = %v %v", confirmed, err)
	}
	if outcome, err := data.PairingOutcome(ctx, "claim", "device"); err != nil || outcome.GrantID != "grant_sqlite_persisted" {
		t.Fatalf("grant was cleared: %#v err = %v", outcome, err)
	}

	// Restart: the durable outcome is the retry path and keeps the same ID.
	data.Close()
	reopened := openSQLiteAt(t, path)
	defer reopened.Close()
	outcome, err = reopened.PairingOutcome(ctx, "claim", "device")
	if err != nil || outcome.GrantID != "grant_sqlite_persisted" {
		t.Fatalf("grant after restart = %#v err = %v", outcome, err)
	}
}

func TestSQLiteHostSummaryReceiptAndGrantGenerationFence(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC().Truncate(time.Millisecond)
	data := openSQLiteAt(t, filepath.Join(t.TempDir(), "access.db"))
	defer data.Close()
	const host, device = "host-summary", "device"
	if _, err := data.EnsureHost(ctx, host); err != nil {
		t.Fatal(err)
	}
	key, op, notice := sqliteCommittedPairingFixture(t, data, ctx, host, device, "claim-g1", now)
	commit := func(op store.PairingOperation, notice *whalereinv1.HostRequest, grantID string, credential byte) {
		t.Helper()
		var proof whalereinv1.PairingClaimResponse
		if err := proto.Unmarshal(op.FinishResponse, &proof); err != nil {
			t.Fatal(err)
		}
		proof.GrantId = grantID
		op.FinishResponse, _ = proto.Marshal(&proof)
		if accepted, err := data.CommitPairing(ctx, op.TokenHash, host, device, key, bytes.Repeat([]byte{credential}, 32), now, notice, &op); err != nil || !accepted {
			t.Fatalf("commit = %v %v", accepted, err)
		}
		before, err := data.AdmissionGrantFor(ctx, host, device)
		if err != nil || before.Active {
			t.Fatalf("unconfirmed grant = %#v %v", before, err)
		}
		if confirmed, err := data.ConfirmPairingHost(ctx, op.ClaimID, host, device, notice.RequestId, grantID, now); err != nil || !confirmed {
			t.Fatalf("confirm = %v %v", confirmed, err)
		}
	}
	commit(op, notice, "g1", 4)
	if revoked, err := data.RevokeExactGrant(ctx, host, device, "other-id", 1, now, nil); err != nil || revoked {
		t.Fatalf("wrong ID revoked = %v %v", revoked, err)
	}
	if revoked, err := data.RevokeExactGrant(ctx, host, device, "g1", 1, now, nil); err != nil || !revoked {
		t.Fatalf("g1 revoke = %v %v", revoked, err)
	}
	key, op, notice = sqliteCommittedPairingFixture(t, data, ctx, host, device, "claim-g2", now)
	commit(op, notice, "g2", 5)
	if revoked, err := data.RevokeExactGrant(ctx, host, device, "g1", 1, now, func() {
		t.Fatal("superseded grant reached the admission fence")
	}); err != nil || revoked {
		t.Fatalf("delayed g1 revoke = %v %v", revoked, err)
	}

	summary := routeproof.Summary{AuthorityID: "authority", DisplayName: "Test Host", AgentCount: 2, ConnectedClients: 1, AtUnixMs: now.Add(-5 * time.Minute).UnixMilli()}
	if saved, err := data.SetHostSummary(ctx, host, 0, summary, now); err != nil || !saved {
		t.Fatalf("summary write = %v %v", saved, err)
	}
	summary.AtUnixMs--
	summary.AgentCount++
	if saved, err := data.SetHostSummary(ctx, host, 0, summary, now.Add(time.Second)); err != nil || saved {
		t.Fatalf("out-of-order summary write = %v %v", saved, err)
	}
	hosts, err := data.ListAuthorizedHostsPage(ctx, device, 10, 0)
	if err != nil || len(hosts) != 1 || hosts[0].DisplayName != "Test Host" || hosts[0].AgentCount != 2 ||
		hosts[0].ConnectedClients != 1 || hosts[0].SummaryReceivedAtUnixMs != now.UnixMilli() {
		t.Fatalf("directory = %#v %v", hosts, err)
	}
	if revoked, err := data.RevokeExactGrant(ctx, host, device, "g2", 2, now, nil); err != nil || !revoked {
		t.Fatalf("g2 revoke = %v %v", revoked, err)
	}
	grant, err := data.AdmissionGrantFor(ctx, host, device)
	if err != nil || grant.Active {
		t.Fatalf("revoked grant = %#v %v", grant, err)
	}
}

func TestSQLitePairingApprovalRejectsMismatchedProof(t *testing.T) {
	ctx := context.Background()
	data := openSQLiteAt(t, filepath.Join(t.TempDir(), "access.db"))
	defer data.Close()
	now := time.Now().UTC()
	const host, device, claim = "host", "device", "claim"
	if _, err := data.EnsureHost(ctx, host); err != nil {
		t.Fatal(err)
	}
	_, _, _ = sqliteCommittedPairingFixture(t, data, ctx, host, device, claim, now)
	const pending = whalereinv1.PairingClaimStatus_PAIRING_CLAIM_STATUS_PENDING_APPROVAL
	digest := bytes.Repeat([]byte{10}, 32)
	if err := data.SavePairingApproval(ctx, claim, digest, pending); err != nil {
		t.Fatal(err)
	}
	if err := data.SavePairingApproval(ctx, claim, bytes.Repeat([]byte{11}, 32), pending); err != store.ErrConflict {
		t.Fatalf("mismatched approval digest = %v", err)
	}
	stored, status, err := data.PairingApproval(ctx, claim)
	if err != nil || !bytes.Equal(stored, digest) || status != pending {
		t.Fatalf("pending record changed (status %v): %v", status, err)
	}
}

func TestSQLiteApprovedPairingCredentialWaitsForItsOwnHostAck(t *testing.T) {
	ctx := context.Background()
	now := time.Now().UTC()
	data := openSQLiteAt(t, filepath.Join(t.TempDir(), "access.db"))
	defer data.Close()
	const device, firstHost, nextHost = "same-device", "previous-host", "next-host"
	for _, host := range []string{firstHost, nextHost} {
		if _, err := data.EnsureHost(ctx, host); err != nil {
			t.Fatal(err)
		}
	}
	fingerprint, operation, notice := sqliteCommittedPairingFixture(t, data, ctx, nextHost, device, "next-claim", now)
	activeHash, proposedHash := bytes.Repeat([]byte{4}, 32), bytes.Repeat([]byte{5}, 32)
	if err := data.CreatePairedDevice(ctx, firstHost, device, fingerprint, activeHash, now); err != nil {
		t.Fatal(err)
	}
	response := &whalereinv1.PairingClaimResponse{}
	if err := proto.Unmarshal(operation.FinishResponse, response); err != nil {
		t.Fatal(err)
	}
	response.GrantId = "approved-grant"
	operation.FinishResponse, _ = proto.Marshal(response)
	if accepted, err := data.CommitPairing(ctx, operation.TokenHash, nextHost, device, fingerprint, proposedHash, now, notice, &operation); err != nil || !accepted {
		t.Fatalf("commit = %v %v", accepted, err)
	}
	if _, err := data.ActiveDeviceByAuthHash(ctx, activeHash); err != nil {
		t.Fatalf("the active credential was withdrawn = %v", err)
	}
	if _, err := data.ActiveDeviceByAuthHash(ctx, proposedHash); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("the new credential was activated before its Host ack = %v", err)
	}
	if confirmed, err := data.ConfirmPairingHost(ctx, operation.ClaimID, nextHost, device, notice.RequestId, response.GrantId, now); err != nil || !confirmed {
		t.Fatalf("confirm = %v %v", confirmed, err)
	}
	if _, err := data.ActiveDeviceByAuthHash(ctx, proposedHash); err != nil {
		t.Fatalf("confirmed credential not active = %v", err)
	}
}

func TestSQLiteExpiresOnlyTheElapsedClientLease(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("fixture-auth"), now); err != nil {
		t.Fatal(err)
	}
	for id, lease := range map[string]time.Time{"elapsed": now.Add(-time.Second), "live": now.Add(time.Minute)} {
		if _, err := data.CreateRequest(ctx, store.Request{
			RequestID: id, HostID: "host", DeviceID: "device", CommandID: id,
			PayloadDigest: bytes.Repeat([]byte{3}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
			ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
			ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
			ClientLeaseUntil: &lease, ClientLeaseState: store.ClientLeaseLive,
			Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
		}); err != nil {
			t.Fatalf("create request: %v", err)
		}
	}
	expired, err := data.ExpireClientLeases(ctx, 4)
	if err != nil || len(expired) != 1 || expired[0].RequestID != "elapsed" {
		t.Fatalf("expire exact client lease: %v, count %d", err, len(expired))
	}
	due, err := data.ClaimDueRequests(ctx, now, 4, time.Second)
	if err != nil || len(due) != 1 || due[0].RequestID != "live" {
		t.Fatalf("expired request remains eligible for forwarding: %v, count %d", err, len(due))
	}
	stored, err := data.GetRequest(ctx, "elapsed")
	if err != nil || stored.ClientLeaseState != store.ClientLeaseExpired {
		t.Fatalf("expiry was not retained: %v", err)
	}
	sibling, err := data.GetRequest(ctx, "live")
	if err != nil || sibling.ClientLeaseState != store.ClientLeaseLive {
		t.Fatalf("live sibling lease changed: %v", err)
	}
}

func TestSQLiteClaimExcludesAnElapsedClientLeaseBeforeSweep(t *testing.T) {
	data, ctx := openSQLite(t)
	now := time.Now().UTC().Truncate(time.Millisecond)
	if err := data.CreatePairedDevice(ctx, "host", "device", "fingerprint", []byte("fixture-auth"), now); err != nil {
		t.Fatal(err)
	}
	for id, lease := range map[string]time.Time{"elapsed": now.Add(-time.Second), "live": now.Add(time.Minute)} {
		if _, err := data.CreateRequest(ctx, store.Request{
			RequestID: id, HostID: "host", DeviceID: "device", CommandID: id,
			PayloadDigest: bytes.Repeat([]byte{3}, 32), Kind: whalereinv1.RequestKind_REQUEST_KIND_COMMAND,
			ProtocolVersion: 1, RelayVersion: 6, Status: whalereinv1.OnlineStatus_received,
			ExpiresAt: now.Add(time.Hour), CreatedAt: now, UpdatedAt: now,
			ClientLeaseUntil: &lease, ClientLeaseState: store.ClientLeaseLive,
			Stamp: &store.GrantStamp{ResultLimitBytes: 1 << 20},
		}); err != nil {
			t.Fatalf("create request: %v", err)
		}
	}
	due, err := data.ClaimDueRequests(ctx, now, 4, time.Second)
	if err != nil || len(due) != 1 || due[0].RequestID != "live" {
		t.Fatalf("claim admitted an elapsed lease before sweep: %v, requests %+v", err, due)
	}
}

func TestSQLiteLatePairingCommitAcknowledgementSurvivesCleanup(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	data, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	now := time.Now().UTC().Truncate(time.Millisecond)
	const host, device, claim, grant = "host", "device", "claim", "approved-grant"
	if _, err := data.EnsureHost(ctx, host); err != nil {
		t.Fatal(err)
	}
	fingerprint, operation, notice := sqliteCommittedPairingFixture(t, data, ctx, host, device, claim, now)
	response := &whalereinv1.PairingClaimResponse{}
	if err := proto.Unmarshal(operation.FinishResponse, response); err != nil {
		t.Fatal(err)
	}
	response.GrantId = grant
	operation.FinishResponse, _ = proto.Marshal(response)
	if accepted, err := data.CommitPairing(ctx, operation.TokenHash, host, device, fingerprint, bytes.Repeat([]byte{4}, 32), now, notice, &operation); err != nil || !accepted {
		t.Fatalf("admit commit: %v %v", accepted, err)
	}
	pending, err := data.PairingEvidence(ctx, notice.RequestId)
	if err != nil || !bytes.Equal(pending.Notice, notice.Body) || len(pending.Result) != 0 {
		t.Fatalf("pairing COMMIT must be stored as evidence: %v", err)
	}
	body, err := proto.Marshal(&whalereinv1.PairingClaimResult{Authorized: true, DeviceId: device, GrantId: grant})
	if err != nil {
		t.Fatal(err)
	}
	// The transient waiter has finished. Apply the WebSocket receipt on the
	// durable request path while the authenticated COMMIT is still live.
	if applied, err := data.ApplyPairingEvidenceResult(ctx, store.PairingEvidenceResult{
		RequestID: notice.RequestId, Status: whalereinv1.OnlineStatus_succeeded,
		Result: body, At: now.Add(time.Second),
	}); err != nil || !applied {
		t.Fatalf("apply late acknowledgement: %v %v", applied, err)
	}
	if _, err := data.DeleteExpiredPairingTokens(ctx, now.Add(time.Hour)); err != nil {
		t.Fatal(err)
	}
	if _, err := data.ClearExpiredBodies(ctx, now.Add(time.Hour)); err != nil {
		t.Fatal(err)
	}
	outcome, err := data.PairingOutcome(ctx, claim, device)
	if err != nil || !outcome.Active || !outcome.HostConfirmed || outcome.GrantID != grant {
		t.Fatalf("late confirmation was not retained: %v", err)
	}
}

// A pairing COMMIT is durable evidence in its own table and never a generic
// request row: command rows and pairing evidence must stay separable so the
// command lane can evolve without carrying pairing state.
func TestSQLitePairingCommitWritesEvidenceNotARequestRow(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	data, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	now := time.Now().UTC().Truncate(time.Millisecond)
	const host, device, claim = "host", "device", "claim"
	if _, err := data.EnsureHost(ctx, host); err != nil {
		t.Fatal(err)
	}
	fingerprint, operation, notice := sqliteCommittedPairingFixture(t, data, ctx, host, device, claim, now)
	if accepted, err := data.CommitPairing(ctx, operation.TokenHash, host, device, fingerprint, bytes.Repeat([]byte{4}, 32), now, notice, &operation); err != nil || !accepted {
		t.Fatalf("admit commit: %v %v", accepted, err)
	}
	if _, err := data.GetRequest(ctx, notice.RequestId); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("pairing evidence must not create a requests row: %v", err)
	}
	evidence, err := data.PairingEvidence(ctx, notice.RequestId)
	if err != nil || !bytes.Equal(evidence.Notice, notice.Body) || evidence.HostID != host || evidence.DeviceID != device {
		t.Fatalf("pairing evidence = %+v, %v", evidence, err)
	}
	if evidence.Status != whalereinv1.OnlineStatus_received {
		t.Fatalf("evidence status = %v", evidence.Status)
	}
	// A managed pairing claim must publish through the evidence fence, not the
	// command fence: the request row intentionally does not exist.
	published := 0
	if err := data.PublishDuringPairingEvidence(ctx, notice.RequestId, func() error {
		published++
		return nil
	}); err != nil || published != 1 {
		t.Fatalf("evidence publish = %d, %v", published, err)
	}
	if err := data.PublishDuringDeviceSession(ctx, notice.RequestId, func() error {
		t.Fatal("command fence must not run for pairing evidence")
		return nil
	}); err == nil {
		t.Fatal("command fence must not find a pairing request row")
	}
}

// The pairing-evidence outbox must be claimable: RETURNING cannot use the
// UPDATE alias, so a prefixed column list silently broke every claim.
func TestSQLitePairingEvidenceClaimLeasesDueRows(t *testing.T) {
	ctx := context.Background()
	path := filepath.Join(t.TempDir(), "access.db")
	data, err := store.Open(ctx, path)
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	now := time.Now().UTC().Truncate(time.Millisecond)
	const host, device, claim = "host", "device", "claim"
	if _, err := data.EnsureHost(ctx, host); err != nil {
		t.Fatal(err)
	}
	fingerprint, operation, notice := sqliteCommittedPairingFixture(t, data, ctx, host, device, claim, now)
	if accepted, err := data.CommitPairing(ctx, operation.TokenHash, host, device, fingerprint, bytes.Repeat([]byte{4}, 32), now, notice, &operation); err != nil || !accepted {
		t.Fatalf("admit commit: %v %v", accepted, err)
	}
	lease := 5 * time.Second
	claimed, err := data.ClaimDuePairingEvidence(ctx, now, 10, lease)
	if err != nil {
		t.Fatalf("first claim: %v", err)
	}
	if len(claimed) != 1 || claimed[0].RequestID != notice.RequestId {
		t.Fatalf("first claim = %+v", claimed)
	}
	again, err := data.ClaimDuePairingEvidence(ctx, now, 10, lease)
	if err != nil {
		t.Fatalf("lease claim: %v", err)
	}
	if len(again) != 0 {
		t.Fatalf("lease must suppress re-claim, got %+v", again)
	}
	later := now.Add(lease + time.Second)
	reclaimed, err := data.ClaimDuePairingEvidence(ctx, later, 10, lease)
	if err != nil {
		t.Fatalf("re-claim: %v", err)
	}
	if len(reclaimed) != 1 {
		t.Fatalf("re-claim after lease = %+v", reclaimed)
	}
	expired := operation.ExpiresAt.Add(time.Second)
	after, err := data.ClaimDuePairingEvidence(ctx, expired, 10, lease)
	if err != nil {
		t.Fatalf("expired claim: %v", err)
	}
	if len(after) != 0 {
		t.Fatalf("expired evidence must not be claimed: %+v", after)
	}
}

func TestSQLiteUsageIncarnationScopesTheReportSequence(t *testing.T) {
	ctx := context.Background()
	data, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer data.Close()
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	first, err := data.UsageReportIncarnation(ctx)
	if err != nil || len(first) < 8 {
		t.Fatalf("incarnation = %q, %v", first, err)
	}
	again, err := data.UsageReportIncarnation(ctx)
	if err != nil || again != first {
		t.Fatalf("incarnation must persist: %q vs %q (%v)", again, first, err)
	}
	if err := data.AdvanceUsageReportSequence(ctx, 7); err != nil {
		t.Fatal(err)
	}
	rotated, err := data.RotateUsageReportIncarnation(ctx)
	if err != nil || rotated == first {
		t.Fatalf("rotation = %q (%v)", rotated, err)
	}
	if sequence, err := data.UsageReportSequence(ctx); err != nil || sequence != 0 {
		t.Fatalf("sequence after rotation = %d, %v", sequence, err)
	}
}
