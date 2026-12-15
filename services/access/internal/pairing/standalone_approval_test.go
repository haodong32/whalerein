package pairing

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/proto"
)

func TestStandaloneStatusRecoversAnApprovedGrantAfterCommitDisconnect(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t)
	f.now = time.Now().UTC()
	path := filepath.Join(t.TempDir(), "access.sqlite")
	open := func() *store.Store {
		t.Helper()
		data, err := store.Open(ctx, path)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(data.Close)
		if err := data.Migrate(ctx); err != nil {
			t.Fatal(err)
		}
		return data
	}
	data := open()
	if _, err := data.EnsureHost(ctx, "h1"); err != nil {
		t.Fatal(err)
	}
	f.service.store = data
	f.service.cfg.ProtocolVersion = config.MaxSupportedProtocolVersion
	approval := statusPending
	commitAvailable := false
	f.transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		claim := &whalereinv1.PairingClaim{}
		if err := proto.Unmarshal(req.GetBody(), claim); err != nil {
			t.Fatal(err)
		}
		switch claim.GetPhase() {
		case whalereinv1.PairingPhase_PAIRING_PHASE_HELLO, whalereinv1.PairingPhase_PAIRING_PHASE_AUTHORIZE:
			return defaultPairingAnswers(req)
		case whalereinv1.PairingPhase_PAIRING_PHASE_COMMIT:
			if claim.GetGrantGeneration() != 1 || len(claim.GetDeviceAuthHash()) != 32 {
				t.Fatalf("COMMIT has generation %d and credential hash length %d", claim.GetGrantGeneration(), len(claim.GetDeviceAuthHash()))
			}
			if !commitAvailable {
				return nil, errors.New("fixture Host disconnected before COMMIT")
			}
		}
		result := &whalereinv1.PairingClaimResult{
			DeviceId: claim.GetDeviceId(), DevicePublicKey: testDeviceEd, DevicePqPublicKey: testDevicePQ,
			DeviceAuthHash: claim.DeviceAuthHash, Status: approval,
		}
		if approval == statusApproved {
			result.GrantId = "approved-grant"
			result.Authorized = true
		}
		body, _ := proto.Marshal(result)
		return &whalereinv1.HostResult{
			RequestId: req.GetRequestId(), HostId: req.GetHostId(), DeviceId: claim.GetDeviceId(),
			Status: whalereinv1.OnlineStatus_succeeded, ResultBody: body,
		}, nil
	}

	invitation, err := f.service.CreateInvitation(ctx, "h1")
	if err != nil {
		t.Fatal(err)
	}
	hello := helloRequest(invitation.GetToken(), "claim", "device")
	hello.ProtocolVersion = f.service.cfg.ProtocolVersion
	if _, err := f.service.Claim(ctx, hello); err != nil {
		t.Fatal(err)
	}
	if _, _, err := data.PairingApproval(ctx, "claim"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("HELLO created an approval: %v", err)
	}
	finish := finishRequest(invitation.GetToken(), "claim", "device")
	finish.ProtocolVersion = f.service.cfg.ProtocolVersion
	reply, err := f.service.Claim(ctx, finish)
	if err != nil || reply.GetStatus() != statusPending || reply.GetDeviceToken() != "" {
		t.Fatalf("FINISH status = %v error = %v", reply.GetStatus(), err)
	}
	if _, err := data.AdmissionGrantFor(ctx, "h1", "device"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("pending claim activated a grant: %v", err)
	}

	poll := proto.Clone(finish).(*whalereinv1.PairingClaimRequest)
	poll.Phase = whalereinv1.PairingPhase_PAIRING_PHASE_STATUS
	tampered := proto.Clone(poll).(*whalereinv1.PairingClaimRequest)
	tampered.HandshakeMessage = []byte("different-proof")
	if _, err := f.service.Claim(ctx, tampered); !errors.Is(err, ErrInvalidClaim) {
		t.Fatalf("tampered STATUS = %v", err)
	}

	f.presence.online["h1"] = false
	reply, err = f.service.Claim(ctx, poll)
	if err != nil || reply.GetStatus() != statusPending || reply.GetDeviceToken() != "" {
		t.Fatalf("offline pending STATUS = %v error = %v", reply.GetStatus(), err)
	}
	f.presence.online["h1"] = true
	f.transport.err = errors.New("fixture Host status response unavailable")
	reply, err = f.service.Claim(ctx, poll)
	if err != nil || reply.GetStatus() != statusPending || reply.GetDeviceToken() != "" {
		t.Fatalf("pending STATUS after response loss = %v error = %v", reply.GetStatus(), err)
	}
	f.transport.err = nil

	approval = statusApproved
	reply, err = f.service.Claim(ctx, poll)
	if err != nil || reply.GetStatus() != statusApproved || reply.GetDeviceToken() != "" {
		t.Fatalf("disconnected STATUS = %v error = %v", reply.GetStatus(), err)
	}
	if grant, err := data.AdmissionGrantFor(ctx, "h1", "device"); err != nil || grant.Active {
		t.Fatalf("unconfirmed grant active = %v error = %v", grant.Active, err)
	}
	data.Close()
	f.service.store = open()
	commitAvailable = true
	reply, err = f.service.Claim(ctx, poll)
	if err != nil || reply.GetStatus() != statusCommitted || reply.GetDeviceToken() != finish.GetDeviceToken() ||
		reply.GetPhase() != poll.GetPhase() || reply.GetGrantId() != "approved-grant" {
		t.Fatalf("recovered STATUS = %v error = %v", reply.GetStatus(), err)
	}
	if grant, err := f.service.store.(*store.Store).AdmissionGrantFor(ctx, "h1", "device"); err != nil || !grant.Active {
		t.Fatalf("confirmed grant active = %v error = %v", grant.Active, err)
	}
}

type pairingStoreWithoutApproval struct{ Store }

func TestStandalonePairingFailsClosedWithoutApprovalPersistence(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t)
	f.service.cfg.ProtocolVersion = config.MaxSupportedProtocolVersion
	_, token := f.invite(t)
	hello := helloRequest(token, "claim", "device")
	hello.ProtocolVersion = f.service.cfg.ProtocolVersion
	if _, err := f.service.Claim(ctx, hello); err != nil {
		t.Fatal(err)
	}
	f.service.store = pairingStoreWithoutApproval{f.store}
	finish := finishRequest(token, "claim", "device")
	finish.ProtocolVersion = f.service.cfg.ProtocolVersion
	if _, err := f.service.Claim(ctx, finish); !errors.Is(err, ErrInternal) {
		t.Fatalf("FINISH with an unavailable approval store = %v", err)
	}
	if len(f.transport.requests) != 1 || len(f.store.grants) != 0 {
		t.Fatal("unrecoverable approval reached the Host or created a grant")
	}
}

func TestStandaloneFinishPreservesHostFence(t *testing.T) {
	ctx := context.Background()
	f := newFixture(t)
	data, err := store.Open(ctx, filepath.Join(t.TempDir(), "access.sqlite"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(data.Close)
	if err := data.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := data.EnsureHost(ctx, "h1"); err != nil {
		t.Fatal(err)
	}
	f.now = time.Now().UTC()
	f.service.store = data
	f.service.cfg.ProtocolVersion = config.MaxSupportedProtocolVersion
	_, token := f.invite(t)
	hello := helloRequest(token, "claim", "device")
	hello.ProtocolVersion = f.service.cfg.ProtocolVersion
	if _, err := f.service.Claim(ctx, hello); err != nil {
		t.Fatal(err)
	}
	f.transport.awaitFn = func(req *whalereinv1.HostRequest) (*whalereinv1.HostResult, error) {
		return &whalereinv1.HostResult{
			RequestId: req.GetRequestId(), HostId: req.GetHostId(), DeviceId: req.GetDeviceId(),
			Status: whalereinv1.OnlineStatus_rejected, ErrorCode: whalereinv1.ErrorCode_pairing_fenced,
		}, nil
	}
	claim := finishRequest(token, "claim", "device")
	claim.ProtocolVersion = f.service.cfg.ProtocolVersion
	if _, err := f.service.Claim(ctx, claim); !errors.Is(err, ErrPairingFenced) {
		t.Fatalf("FINISH = %v, want the terminal Host fence", err)
	}
}
