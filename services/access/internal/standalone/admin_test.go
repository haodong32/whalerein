package standalone

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/whalerein/whalerein/services/access/internal/store"
)

type fakeAdminAuth struct {
	token string
	err   error
}

func (f fakeAdminAuth) AuthenticateAdmin(token string) error {
	if f.err != nil {
		return f.err
	}
	if token != f.token {
		return errors.New("unauthorized")
	}
	return nil
}

type fakeAdminStore struct {
	hosts        []store.StandaloneHost
	hostErr      error
	devices      []store.StandaloneDevice
	deviceErr    error
	disabledAt   time.Time
	disableErr   error
	disableCalls []string
	enableErr    error
	deviceFilter []string
}

func (f *fakeAdminStore) ListStandaloneHosts(context.Context) ([]store.StandaloneHost, error) {
	return f.hosts, f.hostErr
}

func (f *fakeAdminStore) DisableStandaloneHost(_ context.Context, hostID string, _ time.Time) (time.Time, error) {
	f.disableCalls = append(f.disableCalls, hostID)
	if f.disableErr != nil {
		return time.Time{}, f.disableErr
	}
	return f.disabledAt, nil
}

func (f *fakeAdminStore) ListStandaloneDevices(_ context.Context, hostID string) ([]store.StandaloneDevice, error) {
	f.deviceFilter = append(f.deviceFilter, hostID)
	return f.devices, f.deviceErr
}

type fakeAdminPresence struct {
	onlineHosts   map[string]bool
	onlineDevices map[string]bool
	kicked        []string
}

func (f *fakeAdminPresence) IsHostOnline(_ context.Context, hostID string) bool {
	return f.onlineHosts[hostID]
}

func (f *fakeAdminPresence) DeviceOnline(deviceID string) bool {
	return f.onlineDevices[deviceID]
}

func (f *fakeAdminPresence) KickHost(hostID string) int {
	f.kicked = append(f.kicked, hostID)
	return 1
}

type fakeDeviceRevoker struct {
	revoked []string
	err     error
}

func (f *fakeDeviceRevoker) RevokeDevice(_ context.Context, deviceID string) error {
	f.revoked = append(f.revoked, deviceID)
	return f.err
}

type adminFixture struct {
	handler  http.Handler
	store    *fakeAdminStore
	presence *fakeAdminPresence
	devices  *fakeDeviceRevoker
	now      time.Time
}

func newAdminFixture(t *testing.T) *adminFixture {
	t.Helper()
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	enrollment, err := NewEnrollment(EnrollmentDeps{
		Store:     &fakeEnrollmentStore{},
		PublicURL: "https://access.example.com",
		Now:       func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	fakeStore := &fakeAdminStore{disabledAt: now.Add(time.Minute)}
	fakePresence := &fakeAdminPresence{
		onlineHosts: map[string]bool{"host-1": true}, onlineDevices: map[string]bool{"device-1": true},
	}
	revoker := &fakeDeviceRevoker{}
	handler, err := NewAdminHandler(AdminDeps{
		Auth:       fakeAdminAuth{token: "admin-token"},
		Store:      fakeStore,
		Enrollment: enrollment,
		Presence:   fakePresence,
		Devices:    revoker,
		Logger:     slog.New(slog.NewTextHandler(io.Discard, nil)),
		Now:        func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	return &adminFixture{handler: handler.Handler(), store: fakeStore, presence: fakePresence, devices: revoker, now: now}
}

func adminRequest(t *testing.T, handler http.Handler, method, path, token string, body []byte) *httptest.ResponseRecorder {
	t.Helper()
	var reader io.Reader
	if body != nil {
		reader = bytes.NewReader(body)
	}
	request := httptest.NewRequest(method, path, reader)
	if token != "" {
		request.Header.Set("Authorization", "Bearer "+token)
	}
	if body != nil {
		request.Header.Set("Content-Type", "application/json")
	}
	recorder := httptest.NewRecorder()
	handler.ServeHTTP(recorder, request)
	return recorder
}

func TestAdminHandlerValidatesDependencies(t *testing.T) {
	enrollment, err := NewEnrollment(EnrollmentDeps{
		Store: &fakeEnrollmentStore{}, PublicURL: "https://access.example.com",
	})
	if err != nil {
		t.Fatal(err)
	}
	base := AdminDeps{
		Auth: fakeAdminAuth{token: "t"}, Store: &fakeAdminStore{}, Enrollment: enrollment,
		Presence: &fakeAdminPresence{}, Devices: &fakeDeviceRevoker{},
	}
	cases := []struct {
		name string
		deps func(*AdminDeps)
	}{
		{"missing auth", func(d *AdminDeps) { d.Auth = nil }},
		{"missing store", func(d *AdminDeps) { d.Store = nil }},
		{"missing enrollment", func(d *AdminDeps) { d.Enrollment = nil }},
		{"missing presence", func(d *AdminDeps) { d.Presence = nil }},
		{"missing revoker", func(d *AdminDeps) { d.Devices = nil }},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			deps := base
			tc.deps(&deps)
			if _, err := NewAdminHandler(deps); err == nil {
				t.Fatal("incomplete admin dependencies accepted")
			}
		})
	}
}

func TestAdminHandlerRequiresBearerOnEveryRoute(t *testing.T) {
	fixture := newAdminFixture(t)
	routes := []struct{ method, path string }{
		{http.MethodPost, "/v1/standalone/host-enrollment-tokens"},
		{http.MethodGet, "/v1/standalone/hosts"},
		{http.MethodPost, "/v1/standalone/hosts/host-1/revoke"},
		{http.MethodGet, "/v1/standalone/devices"},
		{http.MethodDelete, "/v1/devices/device-1"},
	}
	for _, route := range routes {
		t.Run(route.method+"_"+route.path, func(t *testing.T) {
			for _, token := range []string{"", "wrong-token"} {
				recorder := adminRequest(t, fixture.handler, route.method, route.path, token, nil)
				if recorder.Code != http.StatusUnauthorized {
					t.Fatalf("token %q status = %d body=%s", token, recorder.Code, recorder.Body.String())
				}
				if !strings.Contains(recorder.Body.String(), `"error":"unauthorized"`) {
					t.Fatalf("body = %s", recorder.Body.String())
				}
			}
		})
	}
}

func TestAdminHandlerEnrollmentTokenRoute(t *testing.T) {
	fixture := newAdminFixture(t)
	recorder := adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/host-enrollment-tokens", "admin-token",
		[]byte(`{"maxUses":2,"ttlSeconds":60}`))
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var token EnrollmentToken
	if err := json.Unmarshal(recorder.Body.Bytes(), &token); err != nil {
		t.Fatal(err)
	}
	if token.MaxUses != 2 || token.AccessOrigin != "https://access.example.com" ||
		token.TokenID == "" || token.Token == "" || !strings.HasPrefix(token.EnrollURI, "whalerein://enroll?v=1&") {
		t.Fatalf("token response = %+v", token)
	}
	if token.ExpiresAtUnixMs != fixture.now.Add(time.Minute).UnixMilli() {
		t.Fatalf("expiry = %d", token.ExpiresAtUnixMs)
	}
	if strings.Contains(recorder.Body.String(), "relayCredential") {
		t.Fatal("admin token response leaked relay credential material")
	}

	// An omitted body applies the documented defaults.
	recorder = adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/host-enrollment-tokens", "admin-token", nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("default-body status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var defaults EnrollmentToken
	if err := json.Unmarshal(recorder.Body.Bytes(), &defaults); err != nil {
		t.Fatal(err)
	}
	if defaults.MaxUses != DefaultEnrollmentMaxUses {
		t.Fatalf("default max uses = %d", defaults.MaxUses)
	}

	recorder = adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/host-enrollment-tokens", "admin-token", []byte(`{"maxUses":`))
	if recorder.Code != http.StatusBadRequest || !strings.Contains(recorder.Body.String(), "invalid_request") {
		t.Fatalf("malformed body = %d %s", recorder.Code, recorder.Body.String())
	}
	recorder = adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/host-enrollment-tokens", "admin-token", []byte(`{"maxUses":-2}`))
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("negative max uses = %d %s", recorder.Code, recorder.Body.String())
	}
}

func TestAdminHandlerEnrollmentTokenStoreFailure(t *testing.T) {
	now := time.Date(2026, 12, 23, 10, 0, 0, 0, time.UTC)
	enrollment, err := NewEnrollment(EnrollmentDeps{
		Store:     &fakeEnrollmentStore{createErr: errors.New("disk full")},
		PublicURL: "https://access.example.com", Now: func() time.Time { return now },
	})
	if err != nil {
		t.Fatal(err)
	}
	handler, err := NewAdminHandler(AdminDeps{
		Auth: fakeAdminAuth{token: "admin-token"}, Store: &fakeAdminStore{}, Enrollment: enrollment,
		Presence: &fakeAdminPresence{}, Devices: &fakeDeviceRevoker{},
		Logger: slog.New(slog.NewTextHandler(io.Discard, nil)),
	})
	if err != nil {
		t.Fatal(err)
	}
	recorder := adminRequest(t, handler.Handler(), http.MethodPost,
		"/v1/standalone/host-enrollment-tokens", "admin-token", nil)
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("store failure = %d %s", recorder.Code, recorder.Body.String())
	}
	if strings.Contains(recorder.Body.String(), "disk full") {
		t.Fatal("internal error leaked the store error")
	}
}

func TestAdminHandlerListHostsRoute(t *testing.T) {
	fixture := newAdminFixture(t)
	disabledAt := fixture.now.Add(-time.Hour)
	fixture.store.hosts = []store.StandaloneHost{
		{HostID: "host-1", DisplayName: "Studio Mac", Fingerprint: "fp-1", UpdatedAt: fixture.now, DeviceCount: 2},
		{HostID: "host-2", DisplayName: "Old Mac", Fingerprint: "fp-2", DisabledAt: &disabledAt,
			UpdatedAt: fixture.now.Add(-time.Minute), DeviceCount: 0},
	}
	recorder := adminRequest(t, fixture.handler, http.MethodGet, "/v1/standalone/hosts", "admin-token", nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var response struct {
		Hosts []struct {
			HostID           string `json:"hostId"`
			DisplayName      string `json:"displayName"`
			Fingerprint      string `json:"fingerprint"`
			Online           bool   `json:"online"`
			DeviceCount      int    `json:"deviceCount"`
			DisabledAtUnixMs *int64 `json:"disabledAtUnixMs"`
			UpdatedAtUnixMs  int64  `json:"updatedAtUnixMs"`
		} `json:"hosts"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if len(response.Hosts) != 2 {
		t.Fatalf("hosts = %+v", response.Hosts)
	}
	first := response.Hosts[0]
	if first.HostID != "host-1" || !first.Online || first.DeviceCount != 2 || first.DisabledAtUnixMs != nil {
		t.Fatalf("active host = %+v", first)
	}
	second := response.Hosts[1]
	if second.DisabledAtUnixMs == nil || *second.DisabledAtUnixMs != disabledAt.UnixMilli() {
		t.Fatalf("disabled host = %+v", second)
	}
	body := recorder.Body.String()
	for _, forbidden := range []string{"relayCredential", "relay_credential", "token", "hash"} {
		if strings.Contains(body, forbidden) {
			t.Fatalf("host list exposed %q: %s", forbidden, body)
		}
	}

	fixture.store.hostErr = errors.New("database gone")
	recorder = adminRequest(t, fixture.handler, http.MethodGet, "/v1/standalone/hosts", "admin-token", nil)
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("store failure = %d", recorder.Code)
	}
}

func TestAdminHandlerRevokeHostRoute(t *testing.T) {
	fixture := newAdminFixture(t)
	recorder := adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/hosts/host-1/revoke", "admin-token", nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var response struct {
		HostID           string `json:"hostId"`
		DisabledAtUnixMs int64  `json:"disabledAtUnixMs"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if response.HostID != "host-1" || response.DisabledAtUnixMs != fixture.now.Add(time.Minute).UnixMilli() {
		t.Fatalf("response = %+v", response)
	}
	if len(fixture.presence.kicked) != 1 || fixture.presence.kicked[0] != "host-1" {
		t.Fatalf("kicked = %v", fixture.presence.kicked)
	}
	if len(fixture.store.disableCalls) != 1 {
		t.Fatalf("disable calls = %v", fixture.store.disableCalls)
	}

	recorder = adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/hosts/host:bad/revoke", "admin-token", nil)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("invalid host id = %d", recorder.Code)
	}
	fixture.store.disableErr = store.ErrNotFound
	recorder = adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/hosts/missing/revoke", "admin-token", nil)
	if recorder.Code != http.StatusNotFound {
		t.Fatalf("missing host = %d body=%s", recorder.Code, recorder.Body.String())
	}
	fixture.store.disableErr = errors.New("database gone")
	recorder = adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/hosts/host-1/revoke", "admin-token", nil)
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("store failure = %d", recorder.Code)
	}
}

func TestAdminHandlerListDevicesRoute(t *testing.T) {
	fixture := newAdminFixture(t)
	fixture.store.devices = []store.StandaloneDevice{
		{DeviceID: "device-1", HostID: "host-1"},
		{DeviceID: "device-2", HostID: "host-1", Revoked: true},
	}
	recorder := adminRequest(t, fixture.handler, http.MethodGet,
		"/v1/standalone/devices?hostId=host-1", "admin-token", nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	var response struct {
		Devices []struct {
			DeviceID    string `json:"deviceId"`
			HostID      string `json:"hostId"`
			DisplayName string `json:"displayName"`
			Platform    string `json:"platform"`
			Revoked     bool   `json:"revoked"`
			Online      bool   `json:"online"`
		} `json:"devices"`
	}
	if err := json.Unmarshal(recorder.Body.Bytes(), &response); err != nil {
		t.Fatal(err)
	}
	if len(response.Devices) != 2 {
		t.Fatalf("devices = %+v", response.Devices)
	}
	if !response.Devices[0].Online || response.Devices[0].Revoked || !response.Devices[1].Revoked {
		t.Fatalf("devices = %+v", response.Devices)
	}
	if len(fixture.store.deviceFilter) != 1 || fixture.store.deviceFilter[0] != "host-1" {
		t.Fatalf("filter = %v", fixture.store.deviceFilter)
	}

	recorder = adminRequest(t, fixture.handler, http.MethodGet,
		"/v1/standalone/devices", "admin-token", nil)
	if recorder.Code != http.StatusOK {
		t.Fatalf("unfiltered status = %d", recorder.Code)
	}
	if fixture.store.deviceFilter[len(fixture.store.deviceFilter)-1] != "" {
		t.Fatal("unfiltered request passed a host id")
	}
	recorder = adminRequest(t, fixture.handler, http.MethodGet,
		"/v1/standalone/devices?hostId=host:bad", "admin-token", nil)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("invalid filter = %d", recorder.Code)
	}
	fixture.store.deviceErr = errors.New("database gone")
	recorder = adminRequest(t, fixture.handler, http.MethodGet,
		"/v1/standalone/devices", "admin-token", nil)
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("store failure = %d", recorder.Code)
	}
}

func TestAdminHandlerDeleteDeviceRoute(t *testing.T) {
	fixture := newAdminFixture(t)
	recorder := adminRequest(t, fixture.handler, http.MethodDelete,
		"/v1/devices/device-1", "admin-token", nil)
	if recorder.Code != http.StatusNoContent {
		t.Fatalf("status = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if len(fixture.devices.revoked) != 1 || fixture.devices.revoked[0] != "device-1" {
		t.Fatalf("revoked = %v", fixture.devices.revoked)
	}

	recorder = adminRequest(t, fixture.handler, http.MethodDelete,
		"/v1/devices/"+strings.Repeat("a", 201), "admin-token", nil)
	if recorder.Code != http.StatusBadRequest {
		t.Fatalf("oversized device id = %d", recorder.Code)
	}
	fixture.devices.err = store.ErrNotFound
	recorder = adminRequest(t, fixture.handler, http.MethodDelete,
		"/v1/devices/missing-device", "admin-token", nil)
	if recorder.Code != http.StatusNotFound {
		t.Fatalf("missing device = %d body=%s", recorder.Code, recorder.Body.String())
	}
	fixture.devices.err = errors.New("database gone")
	recorder = adminRequest(t, fixture.handler, http.MethodDelete,
		"/v1/devices/device-1", "admin-token", nil)
	if recorder.Code != http.StatusInternalServerError {
		t.Fatalf("store failure = %d", recorder.Code)
	}
}

func TestAdminHandlerUnknownPathAndMethod(t *testing.T) {
	fixture := newAdminFixture(t)
	recorder := adminRequest(t, fixture.handler, http.MethodGet, "/v1/standalone/nope", "admin-token", nil)
	if recorder.Code != http.StatusNotFound || !strings.Contains(recorder.Body.String(), `"error":"not_found"`) {
		t.Fatalf("unknown path = %d %s", recorder.Code, recorder.Body.String())
	}
	recorder = adminRequest(t, fixture.handler, http.MethodPost, "/v1/standalone/hosts", "admin-token", nil)
	if recorder.Code != http.StatusMethodNotAllowed {
		t.Fatalf("wrong method = %d body=%s", recorder.Code, recorder.Body.String())
	}
	if got := recorder.Header().Get("Allow"); got != "OPTIONS, GET, HEAD" {
		t.Fatalf("wrong method Allow = %q", got)
	}
}
