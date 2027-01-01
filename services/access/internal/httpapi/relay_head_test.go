package httpapi

import (
	"bytes"
	"io"
	"net/http"
	"testing"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/relay"
)

// relayCountingBody counts how many ciphertext bytes the handler read from the
// relay backend. In the real access-http relay this reader is wrapped by
// relayStreamMeter and downloadTracker, so every read byte is charged to the
// workspace and marked as a completed attachment fetch.
type relayCountingBody struct {
	data []byte
	read int
}

func (b *relayCountingBody) Read(p []byte) (int, error) {
	if b.read >= len(b.data) {
		return 0, io.EOF
	}
	n := copy(p, b.data[b.read:])
	b.read += n
	return n, nil
}

func (b *relayCountingBody) Close() error { return nil }

// TestHeadRelayObjectIsRejectedWithoutReadingCiphertext proves HEAD on the
// relay ciphertext route is a 405 method error: it must not invoke relay.Fetch,
// must not read a single ciphertext byte (which the real relay would meter and
// count as an attachment fetch), and must not charge an S3 download plan. GET
// on the same route keeps streaming and metering semantics, and OPTIONS omits
// HEAD from Allow.
func TestHeadRelayObjectIsRejectedWithoutReadingCiphertext(t *testing.T) {
	f, fake := newRelayFixture(t)
	const objectSize = 4096
	body := &relayCountingBody{data: bytes.Repeat([]byte{0x5a}, objectSize)}
	fake.fetchResult = relay.FetchResult{
		Body: body, Length: objectSize, Digest: make([]byte, 32),
		ExpiresAtUnixMs: time.Now().Add(time.Minute).UnixMilli(),
		Mode:            relay.BackendAccessHTTP, OwnerNodeID: "node-1",
	}
	handler := f.server.PublicHandler()
	path := "/v1/relay/objects/" + relayTestObjectID
	headers := map[string]string{RelayEpochHeader: "6"}

	recorder := doRequest(t, handler, http.MethodHead, path, nil, headers)
	assertError(t, recorder, http.StatusMethodNotAllowed, whalereinv1.ErrorCode_invalid_argument)
	if got := recorder.Header().Get("Allow"); got != "OPTIONS, GET, PUT, DELETE" {
		t.Fatalf("HEAD relay object Allow = %q, want %q", got, "OPTIONS, GET, PUT, DELETE")
	}
	if body.read != 0 {
		t.Fatalf("HEAD read %d ciphertext bytes from the relay backend; want 0", body.read)
	}
	if fake.lastFetch.ObjectID != "" {
		t.Fatalf("HEAD invoked relay.Fetch: %+v", fake.lastFetch)
	}

	// OPTIONS advertises the same method set and never reaches Fetch.
	recorder = doRequest(t, handler, http.MethodOptions, path, nil, nil)
	if recorder.Code != http.StatusNoContent || recorder.Body.Len() != 0 {
		t.Fatalf("OPTIONS relay object = %d body=%q, want 204 with no body", recorder.Code, recorder.Body.String())
	}
	if got := recorder.Header().Get("Allow"); got != "OPTIONS, GET, PUT, DELETE" {
		t.Fatalf("OPTIONS relay object Allow = %q, want %q", got, "OPTIONS, GET, PUT, DELETE")
	}
	if fake.lastFetch.ObjectID != "" {
		t.Fatalf("OPTIONS invoked relay.Fetch: %+v", fake.lastFetch)
	}

	// GET keeps its streaming contract: Fetch runs, the body streams once, and
	// the response carries the ciphertext headers.
	recorder = doRequest(t, handler, http.MethodGet, path, nil, headers)
	if recorder.Code != http.StatusOK || recorder.Body.Len() != objectSize {
		t.Fatalf("GET relay object = %d body=%d, want 200 with %d bytes", recorder.Code, recorder.Body.Len(), objectSize)
	}
	if body.read != objectSize {
		t.Fatalf("GET read %d bytes, want %d", body.read, objectSize)
	}
	if fake.lastFetch.ObjectID != relayTestObjectID || fake.lastFetch.RelayVersion != 6 {
		t.Fatalf("GET relay.Fetch request = %+v", fake.lastFetch)
	}
	if got := recorder.Header().Get("Content-Length"); got != "4096" {
		t.Fatalf("GET Content-Length = %q, want 4096", got)
	}
}

// TestHeadRelayObjectDoesNotRequestAnS3DownloadPlan covers the s3 mode shape:
// a HEAD must not run Fetch and therefore never requests or charges a signed
// direct-read plan. GET keeps returning the plan.
func TestHeadRelayObjectDoesNotRequestAnS3DownloadPlan(t *testing.T) {
	f, fake := newRelayFixture(t)
	fake.fetchResult = relay.FetchResult{
		Mode: relay.BackendS3, OwnerNodeID: "node-1", Length: 4,
		Digest: []byte{1, 2, 3, 4}, ExpiresAtUnixMs: 1_700_000_000_000,
		Plan: &relay.DownloadPlan{
			URL:       "https://provider/object?signature=x",
			Headers:   map[string]string{"x-provider": "value"},
			ExpiresAt: time.UnixMilli(1_700_000_000_000),
			Length:    4, Digest: []byte{1, 2, 3, 4},
		},
	}
	handler := f.server.PublicHandler()
	path := "/v1/relay/objects/" + relayTestObjectID
	headers := map[string]string{RelayEpochHeader: "6"}

	recorder := doRequest(t, handler, http.MethodHead, path, nil, headers)
	assertError(t, recorder, http.StatusMethodNotAllowed, whalereinv1.ErrorCode_invalid_argument)
	if fake.lastFetch.ObjectID != "" {
		t.Fatalf("HEAD invoked relay.Fetch and would request/charge an S3 plan: %+v", fake.lastFetch)
	}

	recorder = doRequest(t, handler, http.MethodGet, path, nil, headers)
	if recorder.Code != http.StatusOK || recorder.Body.Len() == 0 {
		t.Fatalf("GET s3 plan = %d body=%q, want 200 plan body", recorder.Code, recorder.Body.String())
	}
	if fake.lastFetch.ObjectID != relayTestObjectID {
		t.Fatalf("GET s3 plan did not invoke relay.Fetch: %+v", fake.lastFetch)
	}
}

// TestHeadOnPostOnlyRelayCollectionStaysMethodError guards the adjacent relay
// collection route: it only accepts POST, so HEAD remains a 405 advertising
// OPTIONS and POST.
func TestHeadOnPostOnlyRelayCollectionStaysMethodError(t *testing.T) {
	f, _ := newRelayFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodHead, "/v1/relay/objects", nil, nil)
	assertError(t, recorder, http.StatusMethodNotAllowed, whalereinv1.ErrorCode_invalid_argument)
	if got := recorder.Header().Get("Allow"); got != "OPTIONS, POST" {
		t.Fatalf("HEAD relay collection Allow = %q, want %q", got, "OPTIONS, POST")
	}
}
