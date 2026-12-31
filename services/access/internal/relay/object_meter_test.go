package relay

import (
	"bytes"
	"context"
	"errors"
	"io"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeObjectQuota struct {
	workspace    string
	workspaceErr error
	block        *store.WorkspaceBlock
	blockMeter   string
	blockErr     error
	charges      map[string]time.Time
	chargeErr    error
	chargeCalls  int
	active       int
	countErr     error
	countCalls   int
}

func newFakeObjectQuota() *fakeObjectQuota {
	return &fakeObjectQuota{workspace: "workspace-1", charges: map[string]time.Time{}}
}

func (f *fakeObjectQuota) chargeKey(objectID, deviceID string) string {
	return objectID + "\x00" + deviceID
}

func (f *fakeObjectQuota) WorkspaceForDevice(context.Context, string, string) (string, error) {
	return f.workspace, f.workspaceErr
}

func (f *fakeObjectQuota) ActiveWorkspaceBlock(_ context.Context, _ string, meter string, _ time.Time) (store.WorkspaceBlock, bool, error) {
	if f.blockErr != nil {
		return store.WorkspaceBlock{}, false, f.blockErr
	}
	if f.block == nil {
		return store.WorkspaceBlock{}, false, nil
	}
	if f.blockMeter != "" && f.blockMeter != meter {
		return store.WorkspaceBlock{}, false, nil
	}
	return *f.block, true, nil
}

func (f *fakeObjectQuota) ChargeObjectDownload(_ context.Context, objectID, deviceID string, now, expiresAt time.Time) (bool, error) {
	f.chargeCalls++
	if f.chargeErr != nil {
		return false, f.chargeErr
	}
	key := f.chargeKey(objectID, deviceID)
	if expires, ok := f.charges[key]; ok && expires.After(now) {
		return false, nil
	}
	f.charges[key] = expiresAt
	return true, nil
}

func (f *fakeObjectQuota) CountActiveWorkspaceObjects(context.Context, string, time.Time) (int, error) {
	f.countCalls++
	return f.active, f.countErr
}

type relayTrafficRecord struct {
	workspace string
	in        uint64
	out       uint64
}

type objectTrafficRecord struct {
	workspace string
	bytes     uint64
	at        time.Time
}

type fakeTrafficMeter struct {
	relay  []relayTrafficRecord
	object []objectTrafficRecord
}

func (f *fakeTrafficMeter) RecordRelayBytes(_ context.Context, workspace string, in, out uint64) {
	f.relay = append(f.relay, relayTrafficRecord{workspace: workspace, in: in, out: out})
}

func (f *fakeTrafficMeter) RecordObjectDownload(_ context.Context, workspace string, bytes uint64, at time.Time) {
	f.object = append(f.object, objectTrafficRecord{workspace: workspace, bytes: bytes, at: at})
}

func newObjectBackendService(t *testing.T, backend *fakeBackend, quota ObjectQuota, meter TrafficMeter, now *time.Time) (*Service, *fakeAuth, *fakeStore) {
	t.Helper()
	if backend.mode == "" {
		backend.mode = BackendS3
	}
	authority := &fakeAuth{}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Backend: backend, Quota: quota, Meter: meter,
		Config: Config{
			Enabled: true, Backend: string(backend.mode), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
			PresignTTL: 10 * time.Minute, MaxInflightObjects: 2,
		},
		Now: func() time.Time { return *now },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, authority, metadata
}

func s3FetchRequest(objectID string) ObjectRequest {
	return ObjectRequest{ObjectID: objectID, RelayVersion: Epoch, BearerToken: "device-token"}
}

func TestS3FetchChargesTheObjectOncePerDeviceWithinPresignTTL(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3, plan: DownloadPlan{
		URL: "https://provider.example/object", ExpiresAt: testNow.Add(5 * time.Minute),
	}}
	quota := newFakeObjectQuota()
	meter := &fakeTrafficMeter{}
	service, authority, metadata := newObjectBackendService(t, backend, quota, meter, &now)
	metadata.grant = testGrant()
	object := testObject()
	object.Backend = string(BackendS3)
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	for range 2 {
		result, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID))
		if err != nil {
			t.Fatalf("fetch: %v", err)
		}
		if result.Plan == nil || result.Plan.URL == "" {
			t.Fatalf("missing plan: %+v", result)
		}
	}
	if quota.chargeCalls != 2 {
		t.Fatalf("charge calls = %d", quota.chargeCalls)
	}
	if len(meter.object) != 1 || meter.object[0].workspace != "workspace-1" ||
		meter.object[0].bytes != uint64(object.Length) || !meter.object[0].at.Equal(testNow) {
		t.Fatalf("object charges = %+v", meter.object)
	}

	// Every recipient Device has its own (object, device) charge.
	object.DeviceID = "device-2"
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-2", SessionID: "session-1"}
	if _, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID)); err != nil {
		t.Fatalf("second recipient fetch: %v", err)
	}
	if len(meter.object) != 2 {
		t.Fatalf("object charges after second recipient = %+v", meter.object)
	}

	// An expired charge may be replaced after the presign TTL.
	quota.charges[quota.chargeKey(object.ObjectID, "device-2")] = testNow.Add(-time.Second)
	if _, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID)); err != nil {
		t.Fatalf("expired charge fetch: %v", err)
	}
	if len(meter.object) != 3 {
		t.Fatalf("expired charge was not replaced: %+v", meter.object)
	}
}

func TestObjectBlockRefusesReserveAndS3Plan(t *testing.T) {
	now := testNow
	until := testNow.Add(5 * time.Minute)
	backend := &fakeBackend{mode: BackendS3, plan: DownloadPlan{
		URL: "https://provider.example/object", ExpiresAt: testNow.Add(time.Minute),
	}}
	quota := newFakeObjectQuota()
	quota.block = &store.WorkspaceBlock{
		WorkspaceID: "workspace-1", Meter: ObjectMeterName, Blocked: true,
		Until: until, Revision: 3,
	}
	service, authority, metadata := newObjectBackendService(t, backend, quota, &fakeTrafficMeter{}, &now)
	metadata.grant = testGrant()
	object := testObject()
	object.Backend = string(BackendS3)
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	_, err := service.Reserve(context.Background(), validS3ReserveRequest())
	var reserveQuota *ObjectQuotaError
	if !errors.As(err, &reserveQuota) || !reserveQuota.ResetAt.Equal(until) {
		t.Fatalf("reserve object block = %v", err)
	}
	if backend.reserveCalls != 0 {
		t.Fatal("blocked reserve reached the backend")
	}

	_, err = service.Fetch(context.Background(), s3FetchRequest(object.ObjectID))
	var fetchQuota *ObjectQuotaError
	if !errors.As(err, &fetchQuota) || !fetchQuota.ResetAt.Equal(until) {
		t.Fatalf("plan object block = %v", err)
	}
	if backend.planCalls != 0 {
		t.Fatal("blocked plan reached the provider")
	}

	// An elapsed block is not enforced and never consumes the object charge.
	quota.block.Until = now
	if _, err := service.Reserve(context.Background(), validS3ReserveRequest()); err != nil {
		t.Fatalf("expired block reserve: %v", err)
	}
	if _, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID)); err != nil {
		t.Fatalf("expired block fetch: %v", err)
	}
}

func TestObjectBlockReadFailureFailsOpen(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3}
	quota := newFakeObjectQuota()
	quota.blockErr = errors.New("block store unavailable")
	service, _, metadata := newObjectBackendService(t, backend, quota, &fakeTrafficMeter{}, &now)
	metadata.grant = testGrant()
	if _, err := service.Reserve(context.Background(), validS3ReserveRequest()); err != nil {
		t.Fatalf("fail-open reserve: %v", err)
	}
	if backend.reserveCalls != 1 {
		t.Fatalf("reserve calls = %d", backend.reserveCalls)
	}
}

func TestObjectDownloadChargeFailureDoesNotWithholdThePlan(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3, plan: DownloadPlan{
		URL: "https://provider.example/object", ExpiresAt: testNow.Add(time.Minute),
	}}
	quota := newFakeObjectQuota()
	quota.chargeErr = errors.New("charge store unavailable")
	meter := &fakeTrafficMeter{}
	service, authority, metadata := newObjectBackendService(t, backend, quota, meter, &now)
	metadata.grant = testGrant()
	object := testObject()
	object.Backend = string(BackendS3)
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	result, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID))
	if err != nil || result.Plan == nil {
		t.Fatalf("plan failed after a charge error: %+v, %v", result, err)
	}
	if len(meter.object) != 0 {
		t.Fatalf("failed charge reached the meter: %+v", meter.object)
	}
}

func TestInFlightCapRefusesAndReleasesTheWorkspaceSlot(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3}
	quota := newFakeObjectQuota()
	service, _, metadata := newObjectBackendService(t, backend, quota, &fakeTrafficMeter{}, &now)
	metadata.grant = testGrant()

	quota.active = 2
	if _, err := service.Reserve(context.Background(), validS3ReserveRequest()); !errors.Is(err, ErrTooManyInflightObjects) {
		t.Fatalf("full cap = %v", err)
	}
	if backend.reserveCalls != 0 {
		t.Fatal("refused reservation reached the backend")
	}

	// Finish or cancel lowers the durable count and the next reservation fits.
	quota.active = 1
	if _, err := service.Reserve(context.Background(), validS3ReserveRequest()); err != nil {
		t.Fatalf("reservation after release: %v", err)
	}
	if backend.reserveCalls != 1 {
		t.Fatalf("reserve calls = %d", backend.reserveCalls)
	}

	// A count failure fails open, while the gate is still released afterwards.
	quota.countErr = errors.New("count unavailable")
	if _, err := service.Reserve(context.Background(), validS3ReserveRequest()); err != nil {
		t.Fatalf("fail-open in-flight count: %v", err)
	}
	if len(service.inflight.gates) != 0 {
		t.Fatalf("in-flight gates leaked: %+v", service.inflight.gates)
	}
}

func TestAccessHTTPStreamsAreAttributedToRelayNotObject(t *testing.T) {
	now := testNow
	payloads := &fakePayloads{}
	quota := newFakeObjectQuota()
	meter := &fakeTrafficMeter{}
	_, authority, metadata := newObjectBackendService(t, &fakeBackend{mode: BackendAccessHTTP}, quota, meter, &now)
	// Build an access-http service explicitly so the fake payload service is
	// used instead of the backend adapter.
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads, Quota: quota, Meter: meter,
		Config: Config{
			Enabled: true, Backend: string(BackendAccessHTTP), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
			PresignTTL: 10 * time.Minute, MaxInflightObjects: 2,
		},
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	metadata.grant = testGrant()
	object := testObject()
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}

	target, err := service.PrepareUpload(context.Background(), UploadRequest{
		ObjectRequest: ObjectRequest{
			ObjectID: object.ObjectID, RelayVersion: Epoch,
			SignedAtUnixMs: testNow.UnixMilli(), Signature: []byte("signed"),
		},
		ContentLength: 4, HasContentLength: true,
	})
	if err != nil {
		t.Fatalf("prepare upload: %v", err)
	}
	if target.Workspace != "workspace-1" {
		t.Fatalf("upload workspace = %q", target.Workspace)
	}
	if err := service.Upload(context.Background(), target, bytes.NewReader([]byte("body"))); err != nil {
		t.Fatalf("upload: %v", err)
	}
	if len(meter.relay) != 1 || meter.relay[0].workspace != "workspace-1" || meter.relay[0].in != 4 || meter.relay[0].out != 0 {
		t.Fatalf("upload relay record = %+v", meter.relay)
	}

	result, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	})
	if err != nil {
		t.Fatalf("fetch: %v", err)
	}
	if result.Body == nil {
		t.Fatal("access-http fetch returned no stream")
	}
	body, err := io.ReadAll(result.Body)
	if err != nil || string(body) != "body" {
		t.Fatalf("stream = %q, %v", body, err)
	}
	if err := result.Body.Close(); err != nil {
		t.Fatal(err)
	}
	if len(meter.relay) != 2 || meter.relay[1].workspace != "workspace-1" ||
		meter.relay[1].in != 0 || meter.relay[1].out != 4 {
		t.Fatalf("download relay record = %+v", meter.relay)
	}
	// Access-http object bytes belong to relay; the object meter stays empty.
	if len(meter.object) != 0 || quota.chargeCalls != 0 {
		t.Fatalf("access-http charged the object meter: %+v calls=%d", meter.object, quota.chargeCalls)
	}
}

func TestObjectBlockRefusesAccessHTTPReserve(t *testing.T) {
	now := testNow
	payloads := &fakePayloads{}
	quota := newFakeObjectQuota()
	quota.block = &store.WorkspaceBlock{
		WorkspaceID: "workspace-1", Meter: ObjectMeterName, Blocked: true,
		Until: now.Add(5 * time.Minute), Revision: 4,
	}
	authority := &fakeAuth{}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads, Quota: quota,
		Config: Config{
			Enabled: true, Backend: string(BackendAccessHTTP), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
			MaxInflightObjects: 2,
		},
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	metadata.grant = testGrant()
	if _, err := service.Reserve(context.Background(), validReserveRequest()); !errors.Is(err, ErrObjectQuota) {
		t.Fatalf("access-http object block = %v", err)
	}
	if len(payloads.reserved) != 0 {
		t.Fatal("blocked access-http reserve reached the payload service")
	}
}

func TestAccessHTTPStreamMeterRecordsOnlyDeliveredBytes(t *testing.T) {
	now := testNow
	payloads := &fakePayloads{}
	quota := newFakeObjectQuota()
	meter := &fakeTrafficMeter{}
	authority := &fakeAuth{}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads, Quota: quota, Meter: meter,
		Config: Config{
			Enabled: true, Backend: string(BackendAccessHTTP), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
			MaxInflightObjects: 2,
		},
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	metadata.grant = testGrant()
	object := testObject()
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}
	result, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	})
	if err != nil {
		t.Fatal(err)
	}
	buffer := make([]byte, 2)
	if _, err := io.ReadFull(result.Body, buffer); err != nil {
		t.Fatal(err)
	}
	if err := result.Body.Close(); err != nil {
		t.Fatal(err)
	}
	if len(meter.relay) != 1 || meter.relay[0].out != 2 {
		t.Fatalf("partial download record = %+v", meter.relay)
	}
}

func TestObjectMeteringStaysInactiveWithoutTheSeams(t *testing.T) {
	now := testNow
	backend := &fakeBackend{mode: BackendS3, plan: DownloadPlan{
		URL: "https://provider.example/object", ExpiresAt: testNow.Add(time.Minute),
	}}
	quota := newFakeObjectQuota()
	// A quota seam without a meter must not charge a download.
	service, authority, metadata := newObjectBackendService(t, backend, quota, nil, &now)
	metadata.grant = testGrant()
	object := testObject()
	object.Backend = string(BackendS3)
	metadata.objects[object.ObjectID] = object
	authority.identity = auth.Identity{DeviceID: "device-1", SessionID: "session-1"}
	if _, err := service.Fetch(context.Background(), s3FetchRequest(object.ObjectID)); err != nil {
		t.Fatalf("fetch without meter: %v", err)
	}
	if quota.chargeCalls != 0 {
		t.Fatalf("charge calls without meter = %d", quota.chargeCalls)
	}

	// A meter without a quota seam cannot attribute an access-http stream.
	payloads := &fakePayloads{}
	meter := &fakeTrafficMeter{}
	standalone, err := New(Dependencies{
		Auth: authority, Store: metadata, Payloads: payloads, Meter: meter,
		Config: Config{
			Enabled: true, NodeID: "node-1", OwnerID: "owner-1",
			Retention: 30 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
		},
		Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	httpObject := object
	httpObject.Backend = string(BackendAccessHTTP)
	metadata.objects[httpObject.ObjectID] = httpObject
	result, err := standalone.Fetch(context.Background(), ObjectRequest{
		ObjectID: httpObject.ObjectID, RelayVersion: Epoch, BearerToken: "device-token",
	})
	if err != nil {
		t.Fatalf("fetch without quota: %v", err)
	}
	if _, err := io.ReadAll(result.Body); err != nil {
		t.Fatal(err)
	}
	_ = result.Body.Close()
	if len(meter.relay) != 0 {
		t.Fatalf("unattributed relay bytes = %+v", meter.relay)
	}

	// The zero-value service and nil dependencies are no-ops.
	var nilService *Service
	if err := nilService.checkObjectBlock(context.Background(), "workspace-1"); err != nil {
		t.Fatalf("nil service block = %v", err)
	}
	release, err := nilService.admitInflight(context.Background(), "workspace-1")
	if err != nil {
		t.Fatalf("nil service cap = %v", err)
	}
	release()
}
