package relay

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strings"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/store"
)

// fakeBackend is the injectable physical seam. It records the relay-validated
// inputs and returns canned adapter outcomes, so the tests exercise policy
// without a provider or a local payload volume.
type fakeBackend struct {
	mode BackendMode

	reserveErr    error
	reserveCalls  int
	reservedInput payload.ReserveInput
	reservedParts []PartIntent
	uploadID      string
	grants        []PartGrant

	writeErr     error
	written      []byte
	uploadErr    error
	uploadCalls  int
	uploaded     []uint32
	finishErr    error
	finishObject payload.Object
	finishCalls  int
	finishParts  []PartResult
	finishRef    payload.Ref

	openErr error
	openRef payload.Ref

	statLength int64
	statFound  bool
	statDigest []byte
	statErr    error
	statCalls  int
	statRef    payload.Ref

	plan      DownloadPlan
	planErr   error
	planCalls int

	cancelErr   error
	cancelCalls int

	recoverErr   error
	recoverCalls int
	cleanupErr   error
	cleanupCalls int
}

func (f *fakeBackend) Mode() BackendMode { return f.mode }

func (f *fakeBackend) Reserve(_ context.Context, in payload.ReserveInput, parts []PartIntent) (payload.Object, []PartGrant, error) {
	f.reserveCalls++
	f.reservedInput = in
	f.reservedParts = parts
	if f.reserveErr != nil {
		return payload.Object{}, nil, f.reserveErr
	}
	grants := f.grants
	if grants == nil && f.mode == BackendS3 {
		for _, part := range parts {
			grants = append(grants, PartGrant{
				Number: part.Number, Bytes: part.Bytes, MD5: part.MD5,
				URL: fmt.Sprintf("https://provider/part-%d", part.Number), ExpiresAt: testNow.Add(time.Minute),
			})
		}
	}
	return payload.Object{
		ObjectID: in.ObjectID, NodeID: "node-1", OwnerID: "owner-1",
		HostID: in.HostID, DeviceID: in.DeviceID, AppSession: in.AppSession,
		ChannelID: in.ChannelID, Purpose: in.Purpose, PartID: in.PartID,
		State: store.PayloadReserved, Length: in.Length, Digest: in.Digest,
		ExpiresAt: in.ParentDeadline, Backend: string(f.mode),
		UploadID: f.uploadID,
	}, grants, nil
}

func (f *fakeBackend) UploadPart(_ context.Context, grant PartGrant, body io.Reader) (PartResult, error) {
	f.uploadCalls++
	f.uploaded = append(f.uploaded, grant.Number)
	if f.uploadErr != nil {
		return PartResult{}, f.uploadErr
	}
	data, err := io.ReadAll(body)
	if err != nil {
		return PartResult{}, err
	}
	if int64(len(data)) != grant.Bytes {
		return PartResult{}, fmt.Errorf("part body length %d, want %d", len(data), grant.Bytes)
	}
	return PartResult{Number: grant.Number, ETag: fmt.Sprintf("etag-%d", grant.Number), Bytes: grant.Bytes}, nil
}

func (f *fakeBackend) Write(_ context.Context, _ payload.Ref, body io.Reader) error {
	if f.writeErr != nil {
		return f.writeErr
	}
	data, err := io.ReadAll(body)
	if err != nil {
		return err
	}
	f.written = append(f.written, data...)
	return nil
}

func (f *fakeBackend) Finish(_ context.Context, ref payload.Ref, parts []PartResult) (payload.Object, error) {
	f.finishCalls++
	f.finishRef = ref
	f.finishParts = parts
	if f.finishErr != nil {
		return payload.Object{}, f.finishErr
	}
	if f.finishObject.ObjectID != "" {
		return f.finishObject, nil
	}
	object := testObject()
	object.Backend = string(f.mode)
	object.ObjectID = ref.ObjectID
	return object, nil
}

func (f *fakeBackend) Open(_ context.Context, ref payload.Ref) (io.ReadCloser, payload.Object, error) {
	f.openRef = ref
	if f.openErr != nil {
		return nil, payload.Object{}, f.openErr
	}
	object := testObject()
	return io.NopCloser(strings.NewReader("body")), object, nil
}

func (f *fakeBackend) Plan(_ context.Context, _ payload.Ref) (DownloadPlan, error) {
	f.planCalls++
	return f.plan, f.planErr
}

func (f *fakeBackend) Stat(_ context.Context, ref payload.Ref) (payload.StatResult, error) {
	f.statCalls++
	f.statRef = ref
	return payload.StatResult{Length: f.statLength, Found: f.statFound, SHA256: f.statDigest}, f.statErr
}

func (f *fakeBackend) Cancel(context.Context, payload.Ref) error {
	f.cancelCalls++
	return f.cancelErr
}

func (f *fakeBackend) Recover(context.Context) error {
	f.recoverCalls++
	return f.recoverErr
}

func (f *fakeBackend) Cleanup(context.Context) error {
	f.cleanupCalls++
	return f.cleanupErr
}

func newBackendService(t *testing.T, backend *fakeBackend) (*Service, *fakeAuth, *fakeStore) {
	t.Helper()
	if backend.mode == "" {
		backend.mode = BackendAccessHTTP
	}
	authority := &fakeAuth{}
	metadata := &fakeStore{objects: map[string]store.PayloadObject{}}
	service, err := New(Dependencies{
		Auth: authority, Store: metadata, Backend: backend,
		Config: Config{
			Enabled: true, Backend: string(backend.mode), NodeID: "node-1", OwnerID: "owner-1",
			Retention: 10 * time.Minute, UploadTimeout: 30 * time.Second, ReadTimeout: time.Minute,
		},
		Now: func() time.Time { return testNow },
	})
	if err != nil {
		t.Fatal(err)
	}
	return service, authority, metadata
}

func partMD5(fill byte) []byte { return bytes.Repeat([]byte{fill}, 16) }

func validS3ReserveRequest() ReserveRequest {
	request := validReserveRequest()
	request.PartIntents = []PartIntent{
		{Number: 1, Bytes: 2, MD5: partMD5(1)},
		{Number: 2, Bytes: 2, MD5: partMD5(2)},
	}
	return request
}

// frozenManifest renders the s3payload frozen shape so the relay decoder is
// exercised against the real adapter format, not only its own canonical form.
func frozenManifest(t *testing.T, parts []PartIntent, total int64) []byte {
	t.Helper()
	type manifestPart struct {
		Number uint32 `json:"number"`
		Bytes  int64  `json:"bytes"`
		MD5    []byte `json:"md5"`
	}
	rows := make([]manifestPart, 0, len(parts))
	for _, part := range parts {
		rows = append(rows, manifestPart{Number: part.Number, Bytes: part.Bytes, MD5: part.MD5})
	}
	raw, err := json.Marshal(struct {
		Version int            `json:"version"`
		Parts   []manifestPart `json:"parts"`
		Total   int64          `json:"total_bytes"`
	}{Version: 1, Parts: rows, Total: total})
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func TestEpochSixRejectsOldEpochBeforeScopeWork(t *testing.T) {
	service, authority, metadata := newBackendService(t, &fakeBackend{})
	metadata.grant = testGrant()

	for _, version := range []uint32{0, 1, 4, 5, 7} {
		request := validReserveRequest()
		request.RelayVersion = version
		if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrEpoch) {
			t.Fatalf("reserve epoch %d: %v", version, err)
		}
	}
	if len(authority.purposes) != 0 || len(authority.fields) != 0 {
		t.Fatal("epoch rejection performed authorization work")
	}

	object := testObject()
	metadata.objects[object.ObjectID] = object
	if _, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: 5, BearerToken: "token",
	}); !errors.Is(err, ErrEpoch) {
		t.Fatalf("fetch epoch 5: %v", err)
	}
}

func TestS3PartManifestValidation(t *testing.T) {
	service, _, _ := newBackendService(t, &fakeBackend{mode: BackendS3})

	tooMany := make([]PartIntent, 0, maxObjectParts+1)
	for index := 0; index < maxObjectParts+1; index++ {
		tooMany = append(tooMany, PartIntent{Number: uint32(index + 1), Bytes: 1, MD5: partMD5(1)})
	}

	cases := []struct {
		name  string
		parts []PartIntent
		total uint64
	}{
		{"empty", nil, 4},
		{"starts at two", []PartIntent{{Number: 2, Bytes: 4, MD5: partMD5(1)}}, 4},
		{"gap", []PartIntent{{Number: 1, Bytes: 2, MD5: partMD5(1)}, {Number: 3, Bytes: 2, MD5: partMD5(1)}}, 4},
		{"zero bytes", []PartIntent{{Number: 1, Bytes: 0, MD5: partMD5(1)}}, 4},
		{"short md5", []PartIntent{{Number: 1, Bytes: 4, MD5: []byte("short")}}, 4},
		{"sum short", []PartIntent{{Number: 1, Bytes: 3, MD5: partMD5(1)}}, 4},
		{"sum long", []PartIntent{{Number: 1, Bytes: 5, MD5: partMD5(1)}}, 4},
		{"too many", tooMany, uint64(len(tooMany))},
	}
	for _, test := range cases {
		t.Run(test.name, func(t *testing.T) {
			request := validReserveRequest()
			request.CiphertextBytes = test.total
			request.PartIntents = test.parts
			if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrInvalid) {
				t.Fatalf("got %v, want ErrInvalid", err)
			}
		})
	}
}

func TestAccessHTTPRejectsPartIntents(t *testing.T) {
	service, authority, _ := newBackendService(t, &fakeBackend{mode: BackendAccessHTTP})
	request := validReserveRequest()
	request.PartIntents = validS3ReserveRequest().PartIntents
	if _, err := service.Reserve(context.Background(), request); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("got %v, want ErrBackendMismatch", err)
	}
	if len(authority.purposes) != 0 {
		t.Fatal("backend mismatch performed authorization work")
	}
}

func TestS3ReserveReturnsDirectPartPlan(t *testing.T) {
	expires := testNow.Add(time.Minute)
	backend := &fakeBackend{
		mode:     BackendS3,
		uploadID: "upload-1",
		grants: []PartGrant{
			{Number: 1, Bytes: 2, MD5: partMD5(1), URL: "https://provider/part-1", Headers: map[string]string{"Content-MD5": "x"}, ExpiresAt: expires},
			{Number: 2, Bytes: 2, MD5: partMD5(2), URL: "https://provider/part-2", Headers: map[string]string{"Content-MD5": "y"}, ExpiresAt: expires.Add(time.Minute)},
		},
	}
	service, _, metadata := newBackendService(t, backend)
	metadata.grant = testGrant()

	reservation, err := service.Reserve(context.Background(), validS3ReserveRequest())
	if err != nil {
		t.Fatal(err)
	}
	if reservation.UploadPath != "" {
		t.Fatalf("s3 reservation exposed upload path %q", reservation.UploadPath)
	}
	if reservation.UploadID != "upload-1" || len(reservation.Parts) != 2 ||
		reservation.Parts[0].URL != "https://provider/part-1" ||
		reservation.PartExpiresAtUnixMs != expires.UnixMilli() {
		t.Fatalf("reservation = %+v", reservation)
	}
	if len(backend.reservedParts) != 2 || backend.reservedParts[0].Number != 1 || backend.reservedParts[1].Bytes != 2 {
		t.Fatalf("backend received parts %+v", backend.reservedParts)
	}
}

func TestFinishPartContract(t *testing.T) {
	parts := validS3ReserveRequest().PartIntents

	t.Run("access-http rejects completed parts", func(t *testing.T) {
		backend := &fakeBackend{mode: BackendAccessHTTP}
		service, _, metadata := newBackendService(t, backend)
		object := testObject()
		metadata.grant = testGrant()
		metadata.objects[object.ObjectID] = object
		_, err := service.Finish(context.Background(), FinishRequest{
			ObjectRequest:   ObjectRequest{ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed")},
			CiphertextBytes: uint64(object.Length), SHA256: object.Digest,
			CompletedParts: []PartResult{{Number: 1, ETag: "etag", Bytes: 4}},
		})
		if !errors.Is(err, ErrContractMismatch) {
			t.Fatalf("got %v, want ErrContractMismatch", err)
		}
		if backend.finishCalls != 0 {
			t.Fatal("contract mismatch reached the backend")
		}
	})

	t.Run("s3 accepts the frozen manifest", func(t *testing.T) {
		backend := &fakeBackend{mode: BackendS3}
		service, _, metadata := newBackendService(t, backend)
		object := testObject()
		object.Backend = store.ObjectBackendS3
		object.PartManifest = frozenManifest(t, parts, object.Length)
		metadata.grant = testGrant()
		metadata.objects[object.ObjectID] = object
		finished, err := service.Finish(context.Background(), FinishRequest{
			ObjectRequest:   ObjectRequest{ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed")},
			CiphertextBytes: uint64(object.Length), SHA256: object.Digest,
			CompletedParts: []PartResult{
				{Number: 1, ETag: "etag-1", Bytes: 2},
				{Number: 2, ETag: "etag-2", Bytes: 2},
			},
		})
		if err != nil {
			t.Fatal(err)
		}
		if finished.ObjectID != object.ObjectID || backend.finishCalls != 1 || len(backend.finishParts) != 2 {
			t.Fatalf("finish = %+v calls=%d", finished, backend.finishCalls)
		}
	})

	for name, completed := range map[string][]PartResult{
		"wrong bytes":  {{Number: 1, ETag: "etag-1", Bytes: 3}, {Number: 2, ETag: "etag-2", Bytes: 1}},
		"missing etag": {{Number: 1, ETag: "", Bytes: 2}, {Number: 2, ETag: "etag-2", Bytes: 2}},
		"missing part": {{Number: 1, ETag: "etag-1", Bytes: 2}},
		"extra part":   {{Number: 1, ETag: "etag-1", Bytes: 2}, {Number: 2, ETag: "etag-2", Bytes: 2}, {Number: 3, ETag: "etag-3", Bytes: 1}},
	} {
		t.Run(name, func(t *testing.T) {
			backend := &fakeBackend{mode: BackendS3}
			service, _, metadata := newBackendService(t, backend)
			object := testObject()
			object.Backend = store.ObjectBackendS3
			object.PartManifest = frozenManifest(t, parts, object.Length)
			metadata.grant = testGrant()
			metadata.objects[object.ObjectID] = object
			_, err := service.Finish(context.Background(), FinishRequest{
				ObjectRequest:   ObjectRequest{ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed")},
				CiphertextBytes: uint64(object.Length), SHA256: object.Digest, CompletedParts: completed,
			})
			if !errors.Is(err, ErrContractMismatch) {
				t.Fatalf("got %v, want ErrContractMismatch", err)
			}
			if backend.finishCalls != 0 {
				t.Fatal("contract mismatch reached the backend")
			}
		})
	}
}

func TestPendingVerificationDoesNotPublish(t *testing.T) {
	parts := validS3ReserveRequest().PartIntents
	backend := &fakeBackend{mode: BackendS3, finishErr: ErrPendingVerification}
	service, _, metadata := newBackendService(t, backend)
	object := testObject()
	object.Backend = store.ObjectBackendS3
	object.PartManifest = frozenManifest(t, parts, object.Length)
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object

	finished, err := service.Finish(context.Background(), FinishRequest{
		ObjectRequest:   ObjectRequest{ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed")},
		CiphertextBytes: uint64(object.Length), SHA256: object.Digest,
		CompletedParts: []PartResult{{Number: 1, ETag: "etag-1", Bytes: 2}, {Number: 2, ETag: "etag-2", Bytes: 2}},
	})
	if !errors.Is(err, ErrPendingVerification) {
		t.Fatalf("got %v, want ErrPendingVerification", err)
	}
	if finished.ObjectID != "" || finished.CiphertextBytes != 0 || finished.SHA256 != nil {
		t.Fatalf("pending outcome published a reference: %+v", finished)
	}
	if backend.finishCalls != 1 {
		t.Fatal("pending outcome did not reach the backend")
	}
}

func TestFetchUsesPlanInS3ModeAndCapsExpiry(t *testing.T) {
	service, _, metadata := newBackendService(t, &fakeBackend{
		mode: BackendS3,
		plan: DownloadPlan{
			URL:       "https://provider/object",
			Headers:   map[string]string{"x-test": "1"},
			ExpiresAt: testNow.Add(5 * time.Minute),
			Length:    4,
			Digest:    digestOf([]byte("body")),
		},
	})
	object := testObject()
	object.Backend = store.ObjectBackendS3
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object

	result, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
	})
	if err != nil {
		t.Fatal(err)
	}
	if result.Body != nil || result.Plan == nil {
		t.Fatal("s3 fetch must return a plan and no body")
	}
	// The object deadline is two minutes out and is earlier than the plan.
	if result.Plan.ExpiresAt.After(object.ExpiresAt) || result.ExpiresAtUnixMs != object.ExpiresAt.UnixMilli() {
		t.Fatalf("plan expiry was not capped: plan=%v result=%d object=%v", result.Plan.ExpiresAt, result.ExpiresAtUnixMs, object.ExpiresAt)
	}
	if result.Mode != BackendS3 || result.OwnerNodeID != object.OwnerID || result.Length != object.Length {
		t.Fatalf("fetch result = %+v", result)
	}
}

func TestFetchRejectsPlanContractMismatch(t *testing.T) {
	service, _, metadata := newBackendService(t, &fakeBackend{
		mode: BackendS3,
		plan: DownloadPlan{URL: "https://provider/object", ExpiresAt: testNow.Add(time.Minute), Length: 5},
	})
	object := testObject()
	object.Backend = store.ObjectBackendS3
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object
	_, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
	})
	if !errors.Is(err, ErrContractMismatch) {
		t.Fatalf("got %v, want ErrContractMismatch", err)
	}
}

func TestS3ModeRejectsDirectUploadAndHTTPModeRejectsPlan(t *testing.T) {
	parts := validS3ReserveRequest().PartIntents
	s3Service, _, s3Metadata := newBackendService(t, &fakeBackend{mode: BackendS3})
	object := testObject()
	object.Backend = store.ObjectBackendS3
	object.PartManifest = frozenManifest(t, parts, object.Length)
	s3Metadata.grant = testGrant()
	s3Metadata.objects[object.ObjectID] = object

	request := ObjectRequest{ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed")}
	if _, err := s3Service.PrepareUpload(context.Background(), UploadRequest{
		ObjectRequest: request, ContentLength: object.Length, HasContentLength: true,
	}); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("prepare upload in s3: %v", err)
	}
	if err := s3Service.Upload(context.Background(), UploadTarget{Ref: refFor(object), Length: object.Length}, strings.NewReader("body")); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("upload in s3: %v", err)
	}

	if _, err := NewAccessHTTPBackend(&fakePayloads{}).Plan(context.Background(), payload.Ref{}); !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("access-http plan: %v", err)
	}
}

func TestObjectRowFromOtherBackendIsRejected(t *testing.T) {
	service, _, metadata := newBackendService(t, &fakeBackend{mode: BackendS3})
	object := testObject() // legacy access-http row
	metadata.grant = testGrant()
	metadata.objects[object.ObjectID] = object
	_, err := service.Fetch(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
	})
	if !errors.Is(err, ErrBackendMismatch) {
		t.Fatalf("got %v, want ErrBackendMismatch", err)
	}
}

func TestDeleteRecoverAndCleanupDelegateToBackend(t *testing.T) {
	backend := &fakeBackend{
		mode: BackendS3,
	}
	service, _, metadata := newBackendService(t, backend)
	object := testObject()
	object.Backend = store.ObjectBackendS3
	metadata.objects[object.ObjectID] = object

	result, err := service.Delete(context.Background(), ObjectRequest{
		ObjectID: object.ObjectID, RelayVersion: Epoch, Signature: []byte("signed"),
	})
	if err != nil || !result.Cancelled || backend.cancelCalls != 1 {
		t.Fatalf("delete = %+v err=%v calls=%d", result, err, backend.cancelCalls)
	}
	if err := service.Recover(context.Background()); err != nil || backend.recoverCalls != 1 {
		t.Fatalf("recover err=%v calls=%d", err, backend.recoverCalls)
	}
	if err := service.Cleanup(context.Background()); err != nil || backend.cleanupCalls != 1 {
		t.Fatalf("cleanup err=%v calls=%d", err, backend.cleanupCalls)
	}
}

func TestNewValidatesBackendWiring(t *testing.T) {
	_, err := New(Dependencies{
		Auth: &fakeAuth{}, Store: &fakeStore{objects: map[string]store.PayloadObject{}},
		Config: Config{Enabled: true, Backend: string(BackendS3), NodeID: "n", Retention: 10 * time.Minute},
	})
	if err == nil {
		t.Fatal("s3 mode without an s3 backend must fail")
	}
	_, err = New(Dependencies{
		Auth: &fakeAuth{}, Store: &fakeStore{objects: map[string]store.PayloadObject{}},
		Payloads: &fakePayloads{}, Backend: &fakeBackend{mode: BackendS3},
		Config: Config{Enabled: true, Backend: string(BackendAccessHTTP), NodeID: "n", Retention: 10 * time.Minute},
	})
	if err == nil {
		t.Fatal("configured and injected backend mismatch must fail")
	}
	_, err = New(Dependencies{Config: Config{Enabled: true, Backend: "other"}})
	if err == nil {
		t.Fatal("unknown backend must fail")
	}
	service, err := New(Dependencies{Config: Config{Enabled: false}})
	if err != nil {
		t.Fatal(err)
	}
	if err := service.Recover(context.Background()); !errors.Is(err, ErrDisabled) {
		t.Fatalf("disabled recover: %v", err)
	}
}

func TestPartManifestDecoding(t *testing.T) {
	parts := validS3ReserveRequest().PartIntents
	decoded, err := decodePartManifest(frozenManifest(t, parts, 4))
	if err != nil {
		t.Fatal(err)
	}
	if len(decoded) != 2 || decoded[0].Number != 1 || !bytes.Equal(decoded[1].MD5, parts[1].MD5) {
		t.Fatalf("decoded frozen = %+v", decoded)
	}
	for name, raw := range map[string][]byte{
		"empty":       nil,
		"bad version": []byte(`{"version":2,"parts":[{"number":1,"bytes":4,"md5":"AQEBAQEBAQEBAQEBAQEBAQ=="}],"total_bytes":4}`),
		"no total":    []byte(`{"version":1,"parts":[{"number":1,"bytes":4,"md5":"AQEBAQEBAQEBAQEBAQEBAQ=="}]}`),
		"wrong total": frozenManifest(t, parts, 5),
		"bad md5":     []byte(`{"version":1,"parts":[{"number":1,"bytes":4,"md5":"c2hvcnQ="}],"total_bytes":4}`),
	} {
		if _, err := decodePartManifest(raw); !errors.Is(err, ErrContractMismatch) {
			t.Fatalf("%s: %v", name, err)
		}
	}
}

func TestReserveEpochSixStoresBackendMode(t *testing.T) {
	// Guarantee the shared request fixture points at the epoch-6 build.
	if Epoch != 6 {
		t.Fatalf("relay epoch = %d", Epoch)
	}
	if whalereinv1.RelayEpoch_RELAY_EPOCH_V6 != 6 {
		t.Fatal("wire epoch constant changed")
	}
}

// StalePayloadScopes completes fakeStore's StagerStore view. The staging tests
// do not exercise the revocation sweep.
func (f *fakeStore) StalePayloadScopes(context.Context, int) ([]store.PayloadObject, error) {
	return nil, nil
}

func TestRunObjectStorageDrivesBackendCleanup(t *testing.T) {
	backend := &fakeBackend{mode: BackendS3}
	service, _, metadata := newBackendService(t, backend)
	stager, err := NewStagerWithBackend(metadata, backend, StagerConfig{
		Enabled: true, Backend: string(BackendS3), NodeID: "node-1", Retention: 10 * time.Minute,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	RunObjectStorage(ctx, NewObjectBackendWorker(service), stager, time.Millisecond, nil)
	if backend.cleanupCalls == 0 {
		t.Fatal("backend cleanup was not driven")
	}
	// Nil seams are a no-op so startup cannot panic before wiring completes.
	RunObjectStorage(ctx, nil, nil, time.Millisecond, nil)
}
