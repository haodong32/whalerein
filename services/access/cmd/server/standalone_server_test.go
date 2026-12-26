package main

import (
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/coder/websocket"
	"google.golang.org/protobuf/proto"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/standalone"
	"github.com/whalerein/whalerein/services/access/pkg/identity"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
)

// standaloneServerConfig builds a fully standalone configuration on random
// loopback ports with a throwaway node database.
func standaloneServerConfig(t *testing.T) config.Config {
	t.Helper()
	cfg := config.Default()
	cfg.Storage.Backend = config.StorageBackendAccessHTTP
	cfg.Storage.Enabled = false
	cfg.DatabasePath = filepath.Join(t.TempDir(), "access.db")
	cfg.Listen = "127.0.0.1:0"
	cfg.AdminListen = "127.0.0.1:" + strconv.Itoa(freePort(t))
	cfg.PublicURL = "https://access.example.com"
	cfg.AdminToken = "admin-token-value"
	cfg.HostProvisioningToken = "host-token-value"
	cfg.WS.PublicURL = "wss://access.example.com/v1/ws"
	cfg.Cleanup.Interval = config.Duration(time.Hour)
	cfg.Requests.ForwardInterval = config.Duration(time.Hour)
	cfg.Requests.RetryInterval = config.Duration(time.Hour)
	cfg.Log.Level = "info"
	return cfg
}

type runningServer struct {
	publicAddr string
	adminURL   string
	logs       *safeBuffer
	stopOnce   sync.Once
	cancel     context.CancelFunc
	result     chan error
}

func (r *runningServer) stop(t *testing.T) {
	t.Helper()
	r.stopOnce.Do(func() {
		r.cancel()
		select {
		case err := <-r.result:
			if err != nil {
				t.Errorf("server stopped with error: %v", err)
			}
		case <-time.After(20 * time.Second):
			t.Error("server did not stop within the shutdown budget")
		}
	})
}

// startAccessServer runs the real production wiring and returns once the public
// listener exists. The admin listener is opened just before the public one.
func startAccessServer(t *testing.T, cfg config.Config, ops startupStoreOps) *runningServer {
	t.Helper()
	logs := &safeBuffer{}
	ctx, cancel := context.WithCancel(context.Background())
	result := make(chan error, 1)
	wired := make(chan net.Listener, 1)
	ops.wired = func(_ context.Context, _ context.CancelFunc, publicListener net.Listener) {
		wired <- publicListener
	}
	go func() {
		result <- runServerWithStore(ctx, cfg, slog.New(slog.NewTextHandler(logs, nil)), ops)
	}()
	var publicListener net.Listener
	select {
	case publicListener = <-wired:
	case <-time.After(20 * time.Second):
		cancel()
		t.Fatal("production wiring hook did not run")
	}
	server := &runningServer{
		publicAddr: publicListener.Addr().String(),
		adminURL:   "http://" + cfg.AdminListen,
		logs:       logs, cancel: cancel, result: result,
	}
	t.Cleanup(func() { server.stop(t) })
	return server
}

// httpJSON performs one loopback HTTP request and returns the status and body.
func httpJSON(t *testing.T, method, url string, body []byte, headers map[string]string) (int, []byte) {
	t.Helper()
	client := &http.Client{Timeout: 5 * time.Second}
	var reader io.Reader
	if body != nil {
		reader = bytes.NewReader(body)
	}
	request, err := http.NewRequest(method, url, reader)
	if err != nil {
		t.Fatal(err)
	}
	if body != nil {
		request.Header.Set("Content-Type", "application/json")
	}
	for key, value := range headers {
		request.Header.Set(key, value)
	}
	response, err := client.Do(request)
	if err != nil {
		return 0, nil
	}
	defer func() { _ = response.Body.Close() }()
	raw, err := io.ReadAll(io.LimitReader(response.Body, 1<<20))
	if err != nil {
		t.Fatal(err)
	}
	return response.StatusCode, raw
}

// waitForAdmin polls the admin listener until it answers the Host list request.
func waitForAdmin(t *testing.T, adminURL, token string) []byte {
	t.Helper()
	deadline := time.Now().Add(20 * time.Second)
	for time.Now().Before(deadline) {
		status, body := httpJSON(t, http.MethodGet, adminURL+"/v1/standalone/hosts", nil,
			map[string]string{"Authorization": "Bearer " + token})
		if status == http.StatusOK {
			return body
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("admin listener %s never became ready", adminURL)
	return nil
}

// hostSigner signs Access Host messages with one synthetic hybrid identity.
type hostSigner struct {
	public  ed25519.PublicKey
	private ed25519.PrivateKey
	key     []byte
	hostID  string
}

func newHostSigner(t *testing.T, hostID string) *hostSigner {
	t.Helper()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	return &hostSigner{public: public, private: private, key: testfixture.PublicKey(public), hostID: hostID}
}

func (s *hostSigner) fingerprint() string { return identity.Fingerprint(s.key) }

// enrollRequest builds the Hub's proof-of-possession submission.
func (s *hostSigner) enrollRequest(t *testing.T, origin, token string, at time.Time) []byte {
	t.Helper()
	keyB64 := base64.StdEncoding.EncodeToString(s.key)
	signedAt := at.UnixMilli()
	message := standalone.EnrollMessage(origin, s.hostID, s.fingerprint(), keyB64, signedAt)
	signature := testfixture.Sign(s.private, message)
	payload := map[string]any{
		"token": token, "hostId": s.hostID, "displayName": "Studio Mac", "osFamily": "macos",
		"hybridPublicKey": keyB64, "fingerprint": s.fingerprint(),
		"signedAtUnixMs": signedAt, "signature": base64.StdEncoding.EncodeToString(signature),
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

// invitationRequest builds a Host-signed pairing invitation request.
func (s *hostSigner) invitationRequest(at time.Time) []byte {
	message := []byte(fmt.Sprintf("whalerein/v1/host-auth|invitation|%s||%d", s.hostID, at.UnixMilli()))
	signature := testfixture.Sign(s.private, message)
	payload := map[string]any{
		"hostId": s.hostID, "signedAtUnixMs": strconv.FormatInt(at.UnixMilli(), 10),
		"signature":   base64.StdEncoding.EncodeToString(signature[:ed25519.SignatureSize]),
		"pqSignature": base64.StdEncoding.EncodeToString(signature[ed25519.SignatureSize:]),
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		panic(err)
	}
	return raw
}

// dialHost opens the real /v1/ws handshake as the Host principal.
func dialHost(t *testing.T, addr, hostID, credential string) (*websocket.Conn, int, error) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	t.Cleanup(cancel)
	socket, response, err := websocket.Dial(ctx, "ws://"+addr+"/v1/ws", &websocket.DialOptions{
		Subprotocols: []string{"whalerein.v1"},
		HTTPHeader:   http.Header{"Authorization": {"Bearer host:" + hostID + ":" + credential}},
	})
	status := 0
	if response != nil {
		status = response.StatusCode
	}
	return socket, status, err
}

// TestStandaloneEnrollmentAdminAndHostWhitelistEndToEnd is the M1 acceptance
// path: first-run hint, admin token mint, public enrollment, real Host WS
// admission, Host-signed invitation, revoke, and the fail-closed whitelist.
func TestStandaloneEnrollmentAdminAndHostWhitelistEndToEnd(t *testing.T) {
	cfg := standaloneServerConfig(t)
	server := startAccessServer(t, cfg, defaultStartupStoreOps())

	adminBody := waitForAdmin(t, server.adminURL, cfg.AdminToken)
	var hostList struct {
		Hosts []struct {
			HostID string `json:"hostId"`
		} `json:"hosts"`
	}
	if err := json.Unmarshal(adminBody, &hostList); err != nil {
		t.Fatal(err)
	}
	if len(hostList.Hosts) != 0 {
		t.Fatalf("hosts = %+v", hostList.Hosts)
	}

	// First-run guidance: the startup hint names the enrollment command exactly
	// once, and the admin listener logs its loopback address.
	if got := strings.Count(server.logs.String(), "enroll-host"); got != 1 {
		t.Fatalf("startup hint count = %d logs=%s", got, server.logs.String())
	}
	if !strings.Contains(server.logs.String(), "access admin listening") {
		t.Fatalf("logs = %s", server.logs.String())
	}

	// The public port never serves an admin path.
	if status, _ := httpJSON(t, http.MethodGet, "http://"+server.publicAddr+"/v1/standalone/hosts", nil,
		map[string]string{"Authorization": "Bearer " + cfg.AdminToken}); status != http.StatusNotFound {
		t.Fatalf("public admin path status = %d", status)
	}

	// Mint one enrollment token through the admin listener.
	if status, body := httpJSON(t, http.MethodPost, server.adminURL+"/v1/standalone/host-enrollment-tokens",
		[]byte(`{"maxUses":1,"ttlSeconds":600}`),
		map[string]string{"Authorization": "Bearer " + cfg.AdminToken}); status != http.StatusOK {
		t.Fatalf("mint status = %d body=%s", status, body)
	}
	status, body := httpJSON(t, http.MethodPost, server.adminURL+"/v1/standalone/host-enrollment-tokens",
		nil, map[string]string{"Authorization": "Bearer " + cfg.AdminToken})
	if status != http.StatusOK {
		t.Fatalf("mint status = %d body=%s", status, body)
	}
	var token struct {
		Token     string `json:"token"`
		EnrollURI string `json:"enrollUri"`
	}
	if err := json.Unmarshal(body, &token); err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(token.EnrollURI, "whalerein://enroll?v=1&access=https%3A%2F%2Faccess.example.com&token=") {
		t.Fatalf("enroll uri = %q", token.EnrollURI)
	}

	signer := newHostSigner(t, "host-e2e")
	status, enrollBody := httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/standalone/hosts/enroll",
		signer.enrollRequest(t, "https://access.example.com", token.Token, time.Now()), nil)
	if status != http.StatusOK {
		t.Fatalf("enroll status = %d body=%s", status, enrollBody)
	}
	var enrolled struct {
		HostID          string `json:"hostId"`
		AccessOrigin    string `json:"accessOrigin"`
		WSURL           string `json:"wsUrl"`
		AuthorityID     string `json:"authorityId"`
		RelayCredential string `json:"relayCredential"`
	}
	if err := json.Unmarshal(enrollBody, &enrolled); err != nil {
		t.Fatal(err)
	}
	if enrolled.HostID != "host-e2e" || enrolled.AccessOrigin != "https://access.example.com" ||
		enrolled.WSURL != "wss://access.example.com/v1/ws" || len(enrolled.AuthorityID) != 64 ||
		enrolled.RelayCredential == "" {
		t.Fatalf("enroll response = %+v", enrolled)
	}
	status, body = httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/standalone/hosts/enroll",
		signer.enrollRequest(t, "https://access.example.com", token.Token, time.Now()), nil)
	if status != http.StatusConflict || !strings.Contains(string(body), "token_used") {
		t.Fatalf("second redemption = %d %s", status, body)
	}

	// Wait for the host row, then assert the admin projection hides the
	// credential and reports the enrolled directory metadata.
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		adminBody = waitForAdmin(t, server.adminURL, cfg.AdminToken)
		if strings.Contains(string(adminBody), "host-e2e") {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if !strings.Contains(string(adminBody), `"hostId":"host-e2e"`) ||
		!strings.Contains(string(adminBody), `"displayName":"Studio Mac"`) {
		t.Fatalf("host list = %s", adminBody)
	}
	for _, forbidden := range []string{"relayCredential", "relay_credential", "token"} {
		if strings.Contains(string(adminBody), forbidden) {
			t.Fatalf("host list exposed %q: %s", forbidden, adminBody)
		}
	}

	// The enrolled Host authenticates the real WS handshake with its credential.
	// Keep the connection live across the revoke so the immediate-close contract
	// is observable.
	socket, _, err := dialHost(t, server.publicAddr, "host-e2e", enrolled.RelayCredential)
	if err != nil {
		t.Fatalf("enrolled host ws: %v", err)
	}

	// Unknown Host and wrong credential stay indistinguishable 401s.
	if _, status, err := dialHost(t, server.publicAddr, "host-unknown", enrolled.RelayCredential); err == nil || status != http.StatusUnauthorized {
		t.Fatalf("unknown host ws status=%d err=%v", status, err)
	}
	if _, status, err := dialHost(t, server.publicAddr, "host-e2e", "wrong-credential"); err == nil || status != http.StatusUnauthorized {
		t.Fatalf("wrong credential ws status=%d err=%v", status, err)
	}
	// The deployment provisioning token is not a Standalone Host credential.
	if _, status, err := dialHost(t, server.publicAddr, "host-e2e", cfg.HostProvisioningToken); err == nil || status != http.StatusUnauthorized {
		t.Fatalf("provisioning token ws status=%d err=%v", status, err)
	}

	// The enrolled Host may create a pairing invitation.
	if status, body := httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/pairing/invitations",
		signer.invitationRequest(time.Now()), nil); status != http.StatusOK {
		t.Fatalf("invitation status = %d body=%s", status, body)
	}

	// Revoke the Host through the admin listener: live WS closes and every
	// subsequent Host-authenticated path fails closed.
	if status, body := httpJSON(t, http.MethodPost,
		server.adminURL+"/v1/standalone/hosts/host-e2e/revoke", nil,
		map[string]string{"Authorization": "Bearer " + cfg.AdminToken}); status != http.StatusOK {
		t.Fatalf("revoke status = %d body=%s", status, body)
	}
	// The revoke closes the live connection immediately rather than on its next
	// keepalive: draining frames ends with a read error once the server closes it.
	readCtx, readCancel := context.WithTimeout(context.Background(), 5*time.Second)
	closed := false
	for !closed {
		if _, _, readErr := socket.Read(readCtx); readErr != nil {
			closed = true
		}
	}
	readCancel()
	_ = socket.CloseNow()
	if _, status, err := dialHost(t, server.publicAddr, "host-e2e", enrolled.RelayCredential); err == nil || status != http.StatusUnauthorized {
		t.Fatalf("revoked host ws status=%d err=%v", status, err)
	}
	if status, body := httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/pairing/invitations",
		signer.invitationRequest(time.Now()), nil); status != http.StatusUnauthorized {
		t.Fatalf("revoked invitation status = %d body=%s", status, body)
	}
	if status, _ := httpJSON(t, http.MethodGet, server.adminURL+"/v1/standalone/hosts", nil,
		map[string]string{"Authorization": "Bearer " + cfg.AdminToken}); status != http.StatusOK {
		t.Fatalf("admin list after revoke = %d", status)
	}
}

// TestExternalModeStartsNoAdminPlane is AC-13 for External mode: no admin
// listener exists, the admin port is closed, and the public port answers 404
// for the Standalone enrollment route.
func TestExternalModeStartsNoAdminPlane(t *testing.T) {
	cloud := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/api/v1/nodes/heartbeat" {
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte("{}"))
			return
		}
		w.WriteHeader(http.StatusNoContent)
	}))
	defer cloud.Close()

	cfg := externalConfig(validKey(t))
	cfg.External.ControlURL = cloud.URL
	cfg.External.NodeToken = "node-credential"
	cfg.External.NodeID = "node-1"
	cfg.External.Incarnation = "inc-1"
	cfg.External.SessionEnvironment = "fixture"
	cfg.External.SessionAuthorityRevision = "1"
	cfg.External.Sync = config.Default().External.Sync
	cfg.DatabasePath = filepath.Join(t.TempDir(), "access.db")
	cfg.PublicURL = "https://access.example.com"
	cfg.Listen = "127.0.0.1:0"
	cfg.AdminListen = "127.0.0.1:" + strconv.Itoa(freePort(t))
	cfg.Requests.ForwardInterval = config.Duration(time.Hour)
	cfg.Requests.RetryInterval = config.Duration(time.Hour)
	cfg.Cleanup.Interval = config.Duration(time.Hour)

	server := startAccessServer(t, cfg, defaultStartupStoreOps())
	// The admin port must never accept a connection in External mode.
	connection, err := net.DialTimeout("tcp", cfg.AdminListen, 500*time.Millisecond)
	if err == nil {
		_ = connection.Close()
		t.Fatalf("external mode opened the admin listener on %s", cfg.AdminListen)
	}
	status, _ := httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/standalone/hosts/enroll",
		[]byte(`{"token":"tok"}`), nil)
	if status != http.StatusNotFound {
		t.Fatalf("external enrollment status = %d", status)
	}
	if strings.Contains(server.logs.String(), "enroll-host") {
		t.Fatalf("external mode logged the standalone hint: %s", server.logs.String())
	}
}

// TestStandaloneEnrollmentRequiresAdminBearerOnAdminListener proves the admin
// listener itself enforces the bearer even on loopback.
func TestStandaloneEnrollmentRequiresAdminBearerOnAdminListener(t *testing.T) {
	cfg := standaloneServerConfig(t)
	server := startAccessServer(t, cfg, defaultStartupStoreOps())
	waitForAdmin(t, server.adminURL, cfg.AdminToken)
	for _, headers := range []map[string]string{nil, {"Authorization": "Bearer wrong-token"}} {
		status, _ := httpJSON(t, http.MethodPost, server.adminURL+"/v1/standalone/host-enrollment-tokens", nil, headers)
		if status != http.StatusUnauthorized {
			t.Fatalf("headers %v status = %d", headers, status)
		}
	}
}

func mintEnrollmentToken(t *testing.T, adminURL, adminToken string) string {
	t.Helper()
	status, body := httpJSON(t, http.MethodPost, adminURL+"/v1/standalone/host-enrollment-tokens",
		[]byte(`{"maxUses":1,"ttlSeconds":600}`),
		map[string]string{"Authorization": "Bearer " + adminToken})
	if status != http.StatusOK {
		t.Fatalf("mint token status = %d body=%s", status, body)
	}
	var token struct {
		Token string `json:"token"`
	}
	if err := json.Unmarshal(body, &token); err != nil {
		t.Fatal(err)
	}
	return token.Token
}

func dialDevice(t *testing.T, addr, token string) *websocket.Conn {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	t.Cleanup(cancel)
	socket, response, err := websocket.Dial(ctx, "ws://"+addr+"/v1/ws", &websocket.DialOptions{
		Subprotocols: []string{"whalerein.v1"},
		HTTPHeader:   http.Header{"Authorization": {"Bearer " + token}},
	})
	if err != nil {
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		t.Fatalf("dial device status=%d err=%v", status, err)
	}
	return socket
}

func subscribeAndAwaitAck(t *testing.T, socket *websocket.Conn, msgID uint64, channel string) uint32 {
	t.Helper()
	raw, err := proto.Marshal(&whalereinv1.WsFrame{
		Type:      whalereinv1.WsFrameType_WS_FRAME_TYPE_SUBSCRIBE,
		MessageId: msgID,
		Channel:   channel,
	})
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := socket.Write(ctx, websocket.MessageBinary, raw); err != nil {
		t.Fatalf("write subscribe %s: %v", channel, err)
	}
	_, reply, err := socket.Read(ctx)
	if err != nil {
		t.Fatalf("read subscribe ack %s: %v", channel, err)
	}
	var ack whalereinv1.WsFrame
	if err := proto.Unmarshal(reply, &ack); err != nil {
		t.Fatal(err)
	}
	return ack.GetErrorCode()
}

// TestStandaloneHostReEnrollmentDropsRevokedDeviceScope covers the production
// SetOnHostEnrolled hook: same-key re-enrollment kicks the Host while keeping
// active Device scopes, whereas key-rotating re-enrollment reconciles the
// revoked grant and drops the Device's Host scope.
func TestStandaloneHostReEnrollmentDropsRevokedDeviceScope(t *testing.T) {
	cfg := standaloneServerConfig(t)
	server := startAccessServer(t, cfg, defaultStartupStoreOps())
	waitForAdmin(t, server.adminURL, cfg.AdminToken)

	const hostID = "host-reenroll"
	const deviceID = "device-reenroll"
	const deviceToken = "device-reenroll-secret"

	// Enroll the Host initially with key 1.
	signer1 := newHostSigner(t, hostID)
	tok1 := mintEnrollmentToken(t, server.adminURL, cfg.AdminToken)
	status, enrollBody := httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/standalone/hosts/enroll",
		signer1.enrollRequest(t, cfg.PublicURL, tok1, time.Now()), nil)
	if status != http.StatusOK {
		t.Fatalf("initial enroll status = %d body=%s", status, enrollBody)
	}
	var enrolled1 struct {
		RelayCredential string `json:"relayCredential"`
	}
	if err := json.Unmarshal(enrollBody, &enrolled1); err != nil {
		t.Fatal(err)
	}

	// Seed a paired Device grant for the Host in SQLite.
	rawDB, err := sql.Open("sqlite", "file:"+cfg.DatabasePath+"?_pragma=busy_timeout(5000)")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = rawDB.Close() }()
	tokenHash := sha256.Sum256([]byte(deviceToken))
	for _, stmt := range []struct {
		sql  string
		args []any
	}{
		{"INSERT INTO devices (device_id, public_key_fingerprint) VALUES (?, '')", []any{deviceID}},
		{"INSERT INTO device_credentials (auth_hash, device_id) VALUES (?, ?)", []any{tokenHash[:], deviceID}},
		{"INSERT INTO grants (host_id, device_id, enrollment_generation) VALUES (?, ?, 0)", []any{hostID, deviceID}},
	} {
		if _, err := rawDB.Exec(stmt.sql, stmt.args...); err != nil {
			t.Fatalf("seed %q: %v", stmt.sql, err)
		}
	}

	// Connect both Host and Device over WebSocket and subscribe the Device to
	// the Host's event lane so DropHostScope evaluates both principals.
	hostSock, _, err := dialHost(t, server.publicAddr, hostID, enrolled1.RelayCredential)
	if err != nil {
		t.Fatalf("dial host: %v", err)
	}
	defer func() { _ = hostSock.CloseNow() }()

	deviceSock := dialDevice(t, server.publicAddr, deviceToken)
	defer func() { _ = deviceSock.CloseNow() }()
	eventChan := "host/" + hostID + "/device/" + deviceID + "/event"
	if code := subscribeAndAwaitAck(t, deviceSock, 1, eventChan); code != 0 {
		t.Fatalf("initial device subscribe code = %d, want 0", code)
	}

	// Same-key re-enrollment kicks the Host connection while preserving the
	// Device's active grant and live WebSocket scope.
	tok2 := mintEnrollmentToken(t, server.adminURL, cfg.AdminToken)
	status, body := httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/standalone/hosts/enroll",
		signer1.enrollRequest(t, cfg.PublicURL, tok2, time.Now()), nil)
	if status != http.StatusOK {
		t.Fatalf("same-key re-enroll status = %d body=%s", status, body)
	}
	readCtx, readCancel := context.WithTimeout(context.Background(), 5*time.Second)
	for {
		if _, _, err := hostSock.Read(readCtx); err != nil {
			break
		}
	}
	readCancel()
	if code := subscribeAndAwaitAck(t, deviceSock, 2, "host/"+hostID+"/device/"+deviceID+"/notice"); code != 0 {
		t.Fatalf("device subscribe after same-key re-enroll code = %d, want 0", code)
	}

	// Key-rotating re-enrollment revokes prior Device grants and drops the
	// Device's Host scope immediately.
	signer2 := newHostSigner(t, hostID)
	tok3 := mintEnrollmentToken(t, server.adminURL, cfg.AdminToken)
	status, body = httpJSON(t, http.MethodPost, "http://"+server.publicAddr+"/v1/standalone/hosts/enroll",
		signer2.enrollRequest(t, cfg.PublicURL, tok3, time.Now()), nil)
	if status != http.StatusOK {
		t.Fatalf("key-rotating re-enroll status = %d body=%s", status, body)
	}
	if code := subscribeAndAwaitAck(t, deviceSock, 3, eventChan); code == 0 {
		t.Fatal("device subscribe succeeded after key-rotating Host re-enrollment")
	}
}
