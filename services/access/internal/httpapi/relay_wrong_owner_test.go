package httpapi

import (
	"context"
	"io"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/auth"
	"github.com/whalerein/whalerein/services/access/internal/payload"
	"github.com/whalerein/whalerein/services/access/internal/relay"
	"github.com/whalerein/whalerein/services/access/internal/store"
	"google.golang.org/protobuf/encoding/protojson"
)

// relayOwnerAuthStub is never consulted on the wrong-owner path: the owner
// check runs before authentication, validation and any storage access.
type relayOwnerAuthStub struct{}

func (relayOwnerAuthStub) AuthenticateDeviceToken(context.Context, string) (auth.Identity, error) {
	return auth.Identity{}, auth.ErrUnauthorized
}

func (relayOwnerAuthStub) AuthorizeHost(context.Context, auth.Identity, string) error {
	return auth.ErrUnauthorized
}

func (relayOwnerAuthStub) AuthenticateRelayRequest(context.Context, string, auth.RelayFields, []byte) error {
	return auth.ErrUnauthorized
}

func (relayOwnerAuthStub) ReleaseRelaySignature(context.Context, string, auth.RelayFields, []byte) error {
	return nil
}

type relayOwnerStoreStub struct{}

func (relayOwnerStoreStub) GetRequest(context.Context, string) (store.Request, error) {
	return store.Request{}, store.ErrNotFound
}

func (relayOwnerStoreStub) GetPayload(context.Context, string) (store.PayloadObject, error) {
	return store.PayloadObject{}, store.ErrNotFound
}

func (relayOwnerStoreStub) AdmissionGrantFor(context.Context, string, string) (store.AdmissionGrant, error) {
	return store.AdmissionGrant{}, store.ErrNotFound
}

func (relayOwnerStoreStub) AttachmentFenceGeneration(context.Context, string, string) (int64, error) {
	return 0, nil
}

func (relayOwnerStoreStub) BumpAttachmentFence(context.Context, string, string, time.Time, int) (int64, error) {
	return 0, nil
}

type relayOwnerPayloadsStub struct{}

func (relayOwnerPayloadsStub) Reserve(context.Context, payload.ReserveInput) (payload.Object, error) {
	return payload.Object{}, payload.ErrDisabled
}

func (relayOwnerPayloadsStub) Write(context.Context, payload.Ref, io.Reader) error {
	return payload.ErrDisabled
}

func (relayOwnerPayloadsStub) Finish(context.Context, payload.Ref) (payload.Object, error) {
	return payload.Object{}, payload.ErrDisabled
}

func (relayOwnerPayloadsStub) Open(context.Context, payload.Ref) (io.ReadCloser, payload.Object, error) {
	return nil, payload.Object{}, payload.ErrDisabled
}

func (relayOwnerPayloadsStub) Stat(context.Context, payload.Ref) (payload.StatResult, error) {
	return payload.StatResult{}, payload.ErrDisabled
}

func (relayOwnerPayloadsStub) Cancel(context.Context, payload.Ref) error {
	return payload.ErrDisabled
}

// The wire contract says a wrong-owner answer names the authoritative owner
// in WhaleRein-Owner-Node. The authoritative owner is the node serving the
// path (its configured owner id), never the caller-supplied value that was
// just rejected; echoing the request value gives a client no way to recover.
func TestRelayWrongOwnerHeaderNamesTheAuthoritativeOwner(t *testing.T) {
	f, _ := newRelayFixture(t)
	service, err := relay.New(relay.Dependencies{
		Auth:     relayOwnerAuthStub{},
		Store:    relayOwnerStoreStub{},
		Payloads: relayOwnerPayloadsStub{},
		Config: relay.Config{
			Enabled:       true,
			NodeID:        "node-a",
			OwnerID:       "node-a",
			Retention:     24 * time.Hour,
			UploadTimeout: 2 * time.Minute,
			ReadTimeout:   time.Minute,
		},
	})
	if err != nil {
		t.Fatalf("relay.New: %v", err)
	}
	f.server.deps.Relay = service

	recorder := doRequest(t, f.server.PublicHandler(), http.MethodPost, "/v1/relay/objects", relayReserveBody(relay.Epoch), map[string]string{
		RelayOwnerNodeHeader: "node-b",
	})
	assertError(t, recorder, http.StatusConflict, whalereinv1.ErrorCode_conflict)
	if got := recorder.Header().Get(RelayOwnerNodeHeader); got != "node-a" {
		t.Fatalf("WhaleRein-Owner-Node = %q, want the authoritative owner %q", got, "node-a")
	}
	var response whalereinv1.ErrorResponse
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if response.GetReason() != "wrong_owner_path" {
		t.Fatalf("reason = %q, want wrong_owner_path", response.GetReason())
	}
}
