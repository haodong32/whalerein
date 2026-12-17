package httpapi

import (
	"bytes"
	"context"
	"errors"
	"log/slog"
	"net/http"
	"strings"
	"testing"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/pairing"
	"google.golang.org/protobuf/encoding/protojson"
)

type fakeDirectory struct {
	directory *whalereinv1.HostDirectory
	err       error
	calls     int
	hostID    string
	token     string
}

func (f *fakeDirectory) HostDirectory(_ context.Context, hostID, invitation string) (*whalereinv1.HostDirectory, error) {
	f.calls++
	f.hostID = hostID
	f.token = invitation
	return f.directory, f.err
}

func TestHostDirectoryRouteReturnsDisplayMetadataOnly(t *testing.T) {
	f := newAPIFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/directory", nil,
		map[string]string{"Authorization": "Bearer invitation-token"})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var directory whalereinv1.HostDirectory
	if err := protojson.Unmarshal(recorder.Body.Bytes(), &directory); err != nil {
		t.Fatal(err)
	}
	if directory.GetHostId() != "h1" || directory.GetDisplayName() != "Studio Mac" || directory.GetOsFamily() != "macos" {
		t.Fatalf("directory = %+v", &directory)
	}
	if recorder.Header().Get("Cache-Control") != "no-store" {
		t.Fatalf("cache-control = %q", recorder.Header().Get("Cache-Control"))
	}
	if f.directory.hostID != "h1" || f.directory.token != "invitation-token" {
		t.Fatal("directory service did not receive the expected Host and invitation")
	}
}

func TestHostDirectoryRouteHidesEveryInvalidInvitation(t *testing.T) {
	for name, tc := range map[string]struct {
		path  string
		token string
		err   error
	}{
		"missing token":    {path: "/v1/hosts/h1/directory", token: ""},
		"malformed token":  {path: "/v1/hosts/h1/directory", token: "Basic abc"},
		"unknown token":    {path: "/v1/hosts/h1/directory", token: "Bearer unknown", err: pairing.ErrHostNotFound},
		"used token":       {path: "/v1/hosts/h1/directory", token: "Bearer used", err: pairing.ErrHostNotFound},
		"expired token":    {path: "/v1/hosts/h1/directory", token: "Bearer expired", err: pairing.ErrHostNotFound},
		"wrong host token": {path: "/v1/hosts/h2/directory", token: "Bearer other-host", err: pairing.ErrHostNotFound},
	} {
		t.Run(name, func(t *testing.T) {
			f := newAPIFixture(t)
			f.directory.err = tc.err
			headers := map[string]string{}
			if tc.token != "" {
				headers["Authorization"] = tc.token
			}
			recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet, tc.path, nil, headers)
			assertError(t, recorder, http.StatusNotFound, whalereinv1.ErrorCode_not_found)
			if tc.token == "" && f.directory.calls != 0 {
				t.Fatal("missing token reached the store")
			}
		})
	}
}

func TestHostDirectoryRouteRejectsBadHostID(t *testing.T) {
	f := newAPIFixture(t)
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/bad%7Cid/directory", nil,
		map[string]string{"Authorization": "Bearer invitation-token"})
	assertError(t, recorder, http.StatusBadRequest, whalereinv1.ErrorCode_invalid_argument)
	if f.directory.calls != 0 {
		t.Fatal("invalid host id reached the store")
	}
}

func TestHostDirectoryRouteMapsStoreFailureToUnavailable(t *testing.T) {
	f := newAPIFixture(t)
	f.directory.err = errors.New("database unavailable")
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/directory", nil,
		map[string]string{"Authorization": "Bearer invitation-token"})
	assertError(t, recorder, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable)
}

func TestHostDirectoryRouteNeverLogsTokenOrDisplayValues(t *testing.T) {
	f := newAPIFixture(t)
	var logs bytes.Buffer
	f.server.deps.Logger = slog.New(slog.NewTextHandler(&logs, nil))
	token := "secret-invitation-token-value"

	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/directory", nil,
		map[string]string{"Authorization": "Bearer " + token})
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	f.directory.err = pairing.ErrHostNotFound
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/directory", nil,
		map[string]string{"Authorization": "Bearer " + token})
	assertError(t, recorder, http.StatusNotFound, whalereinv1.ErrorCode_not_found)
	f.directory.err = errors.New("database unavailable")
	recorder = doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/directory", nil,
		map[string]string{"Authorization": "Bearer " + token})
	assertError(t, recorder, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable)

	logged := logs.String()
	for _, secret := range []string{token, "Studio Mac", "macos"} {
		if strings.Contains(logged, secret) {
			t.Fatalf("log leaked %q: %s", secret, logged)
		}
	}
}

func TestHostDirectoryRouteWithoutServiceIsUnavailable(t *testing.T) {
	f := newAPIFixture(t)
	f.server.deps.Directory = nil
	recorder := doRequest(t, f.server.PublicHandler(), http.MethodGet, "/v1/hosts/h1/directory", nil,
		map[string]string{"Authorization": "Bearer invitation-token"})
	assertError(t, recorder, http.StatusServiceUnavailable, whalereinv1.ErrorCode_unavailable)
}
