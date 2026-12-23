//go:build acceptance

// Package acceptance drives the deployed WhaleRein Access node over its
// in-process WebSocket transport and the node-local SQLite database. It is
// opt-in and expects the Compose stack from deploy/compose/stack.yaml, started
// with the acceptance override, to be running.
//
//	WHALEREIN_ACCEPTANCE=1 go test -tags acceptance ./tests/acceptance -v
//
// The test never prints device credentials.
package acceptance

import (
	"context"
	"crypto/ed25519"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/pkg/identity/testfixture"
	"github.com/whalerein/whalerein/services/access/pkg/routeproof"
	"google.golang.org/protobuf/proto"
)

// The WebSocket envelope is a fixed big-endian layout shared with Access.
const (
	frameVersion uint8 = 1

	frameSubscribe   uint8 = 1
	frameUnsubscribe uint8 = 2
	framePublish     uint8 = 3
	frameDeliver     uint8 = 4
	frameAck         uint8 = 5
	framePing        uint8 = 6
	framePong        uint8 = 7
	frameReauth      uint8 = 8
	frameClose       uint8 = 9

	wsSubprotocol = "whalerein.v1"
	wsFrameLimit  = 1 << 20
)

type wireFrame struct {
	Type        uint8
	Flags       uint16
	MessageID   uint64
	Seq         uint64
	Deadline    int64
	ErrorCode   uint32
	Channel     string
	Correlation string
	Body        []byte
}

func encodeFrame(frame wireFrame) []byte {
	wire := &whalereinv1.WsFrame{
		Type:           whalereinv1.WsFrameType(frame.Type),
		Flags:          uint32(frame.Flags),
		MessageId:      frame.MessageID,
		DeadlineUnixMs: frame.Deadline,
		ErrorCode:      frame.ErrorCode,
		Channel:        frame.Channel,
		Body:           frame.Body,
	}
	if frame.Correlation != "" {
		wire.Correlation = []byte(frame.Correlation)
	}
	raw, err := proto.Marshal(wire)
	if err != nil {
		panic(err)
	}
	return raw
}

func decodeFrame(raw []byte) (wireFrame, error) {
	if len(raw) == 0 || len(raw) > wsFrameLimit {
		return wireFrame{}, fmt.Errorf("invalid frame size")
	}
	var wire whalereinv1.WsFrame
	if err := proto.Unmarshal(raw, &wire); err != nil {
		return wireFrame{}, err
	}
	return wireFrame{
		Type:        uint8(wire.Type),
		Flags:       uint16(wire.Flags),
		MessageID:   wire.MessageId,
		Deadline:    wire.DeadlineUnixMs,
		ErrorCode:   wire.ErrorCode,
		Channel:     wire.Channel,
		Correlation: string(wire.Correlation),
		Body:        wire.Body,
	}, nil
}

// wsClient is one authenticated WebSocket peer speaking the Access frame
// contract: subscribe ACK, reliable DELIVER/ACK and best-effort channels.
type wsClient struct {
	id     string
	conn   *websocket.Conn
	msgs   chan wireFrame
	closed chan struct{}
	once   sync.Once

	writeMu sync.Mutex
	nextID  atomic.Uint64

	waitersMu sync.Mutex
	waiters   map[uint64]chan wireFrame
}

func (c *wsClient) close() {
	c.once.Do(func() {
		if c.conn != nil {
			_ = c.conn.Close(websocket.StatusNormalClosure, "closed")
		}
	})
}

func (c *wsClient) connect(t *testing.T, endpoint, id, username, password string) {
	t.Helper()
	url := "ws://" + endpoint + "/v1/ws"
	token := password
	if strings.HasPrefix(username, "host:") {
		token = username + ":" + password
	}
	header := http.Header{}
	header.Set("Authorization", "Bearer "+token)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	conn, response, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{wsSubprotocol},
		HTTPHeader:   header,
	})
	if err != nil {
		status := 0
		if response != nil {
			status = response.StatusCode
		}
		t.Fatalf("connect %s: %v (status %d)", username[:min(len(username), 12)], err, status)
	}
	c.id = id
	c.conn = conn
	c.msgs = make(chan wireFrame, 256)
	c.closed = make(chan struct{})
	c.waiters = make(map[uint64]chan wireFrame)
	go c.readLoop()
}

func (c *wsClient) readLoop() {
	defer close(c.closed)
	for {
		_, raw, err := c.conn.Read(context.Background())
		if err != nil {
			return
		}
		frame, err := decodeFrame(raw)
		if err != nil {
			return
		}
		switch frame.Type {
		case frameAck:
			c.waitersMu.Lock()
			waiter := c.waiters[frame.MessageID]
			delete(c.waiters, frame.MessageID)
			c.waitersMu.Unlock()
			if waiter != nil {
				select {
				case waiter <- frame:
				default:
				}
			}
		case frameDeliver:
			select {
			case c.msgs <- frame:
			default:
			}
			_ = c.writeFrame(wireFrame{Type: frameAck, MessageID: frame.MessageID})
		}
	}
}

func (c *wsClient) writeFrame(frame wireFrame) error {
	if c.conn == nil {
		return fmt.Errorf("connection closed")
	}
	return c.conn.Write(context.Background(), websocket.MessageBinary, encodeFrame(frame))
}

func (c *wsClient) request(t *testing.T, frame wireFrame) error {
	t.Helper()
	frame.MessageID = c.nextID.Add(1)
	waiter := make(chan wireFrame, 1)
	c.waitersMu.Lock()
	c.waiters[frame.MessageID] = waiter
	c.waitersMu.Unlock()
	if err := c.writeFrame(frame); err != nil {
		// Callers decide what a lost write means: a normal test fails, while the
		// shutdown journey treats the server closing on purpose as teardown.
		return fmt.Errorf("write frame: %w", err)
	}
	select {
	case response := <-waiter:
		if response.ErrorCode != 0 {
			return fmt.Errorf("reason %d", response.ErrorCode)
		}
		return nil
	case <-c.closed:
		return fmt.Errorf("connection closed")
	case <-time.After(5 * time.Second):
		select {
		case <-c.closed:
			return fmt.Errorf("connection closed")
		default:
		}
		return fmt.Errorf("no acknowledgement")
	}
}

func (c *wsClient) publish(t *testing.T, channel string, payload []byte) error {
	t.Helper()
	return c.request(t, wireFrame{Type: framePublish, Channel: channel, Body: payload})
}

func (c *wsClient) subscribe(t *testing.T, channel string) error {
	t.Helper()
	return c.request(t, wireFrame{Type: frameSubscribe, Channel: channel})
}

// next returns the first delivered body on a channel with the prefix. Reliable
// deliveries are acknowledged by the read loop.
func (c *wsClient) next(t *testing.T, prefix string, timeout time.Duration) []byte {
	t.Helper()
	deadline := time.After(timeout)
	for {
		select {
		case frame := <-c.msgs:
			if strings.HasPrefix(frame.Channel, prefix) {
				return frame.Body
			}
		case <-deadline:
			return nil
		}
	}
}

// nextCorrelated returns the first delivered frame on a channel prefix whose
// correlation matches, acknowledging reliable deliveries like next.
func (c *wsClient) nextCorrelated(t *testing.T, prefix, correlation string, timeout time.Duration) (wireFrame, bool) {
	t.Helper()
	deadline := time.After(timeout)
	for {
		select {
		case frame := <-c.msgs:
			if strings.HasPrefix(frame.Channel, prefix) && frame.Correlation == correlation {
				return frame, true
			}
		case <-deadline:
			return wireFrame{}, false
		}
	}
}

// ensureRequestLanes subscribes the device connection to the server-originated
// reply lanes of the durable command lane.
func (c *wsClient) ensureRequestLanes(t *testing.T, hostID, deviceID string) {
	t.Helper()
	if err := c.subscribeRequestLanes(t, hostID, deviceID); err != nil {
		t.Fatalf("%v", err)
	}
}

// subscribeRequestLanes is ensureRequestLanes without test failure. Journeys
// that drive a live client through a deliberate shutdown expect the subscribe
// acknowledgement to be lost, and must stop polling instead of failing.
func (c *wsClient) subscribeRequestLanes(t *testing.T, hostID, deviceID string) error {
	t.Helper()
	for _, lane := range []string{"receipt", "state", "heartbeat-ack"} {
		if err := c.subscribe(t, deviceChannel(hostID, deviceID, lane)); err != nil {
			return fmt.Errorf("subscribe %s lane: %w", lane, err)
		}
	}
	return nil
}

// submitCommandWS publishes a durable command over the WebSocket request lane
// and returns its receipt. A nil receipt means no reply arrived in time.
func (c *wsClient) submitCommandWS(t *testing.T, hostID, deviceID string, request *whalereinv1.HostRequest) (*whalereinv1.RequestReceipt, uint32) {
	t.Helper()
	c.ensureRequestLanes(t, hostID, deviceID)
	body, err := proto.Marshal(request)
	if err != nil {
		t.Fatalf("encode command: %v", err)
	}
	if err := c.publish(t, deviceChannel(hostID, deviceID, "command"), body); err != nil {
		t.Fatalf("publish command: %v", err)
	}
	frame, ok := c.nextCorrelated(t, deviceChannel(hostID, deviceID, "receipt"), request.GetRequestId(), 10*time.Second)
	if !ok {
		return nil, 0
	}
	receipt := &whalereinv1.RequestReceipt{}
	if err := proto.Unmarshal(frame.Body, receipt); err != nil {
		t.Fatalf("decode command receipt: %v", err)
	}
	return receipt, frame.ErrorCode
}

// publishWithCorrelation sends a PUBLISH carrying a correlation and waits for
// the control acknowledgement by message id.
func (c *wsClient) publishWithCorrelation(t *testing.T, channel, correlation string, body []byte) error {
	t.Helper()
	return c.request(t, wireFrame{Type: framePublish, Channel: channel, Correlation: correlation, Body: body})
}

// readRequestWS reads one durable request over the WebSocket request lane.
func (c *wsClient) readRequestWS(t *testing.T, hostID, deviceID, requestID string) (*whalereinv1.RequestState, uint32) {
	t.Helper()
	return c.readRequestWSWithin(t, hostID, deviceID, requestID, 10*time.Second)
}

// readRequestWSWithin is readRequestWS with an explicit reply deadline.
func (c *wsClient) readRequestWSWithin(t *testing.T, hostID, deviceID, requestID string, timeout time.Duration) (*whalereinv1.RequestState, uint32) {
	t.Helper()
	state, code, err := c.readRequestTolerant(t, hostID, deviceID, requestID, timeout)
	if err != nil {
		t.Fatalf("%v", err)
	}
	return state, code
}

// readRequestTolerant is readRequestWSWithin that reports a lost connection
// instead of failing the test, so a caller driving a deliberate server
// shutdown can treat the teardown as the poll loop's stop condition.
func (c *wsClient) readRequestTolerant(t *testing.T, hostID, deviceID, requestID string, timeout time.Duration) (*whalereinv1.RequestState, uint32, error) {
	t.Helper()
	if err := c.subscribeRequestLanes(t, hostID, deviceID); err != nil {
		return nil, 0, err
	}
	if err := c.publishWithCorrelation(t, deviceChannel(hostID, deviceID, "read"), requestID, nil); err != nil {
		return nil, 0, fmt.Errorf("publish read: %w", err)
	}
	reply, ok := c.nextCorrelated(t, deviceChannel(hostID, deviceID, "state"), requestID, timeout)
	if !ok {
		return nil, 0, nil
	}
	state := &whalereinv1.RequestState{}
	if err := proto.Unmarshal(reply.Body, state); err != nil {
		return nil, 0, fmt.Errorf("decode request state: %w", err)
	}
	return state, reply.ErrorCode, nil
}

func hostChannel(hostID, suffix string) string {
	return "host/" + hostID + "/" + suffix
}

func deviceChannel(hostID, deviceID, suffix string) string {
	return "host/" + hostID + "/device/" + deviceID + "/" + suffix
}

type stack struct {
	root              *testing.T
	wsAddr            string
	accessURL         string
	databasePath      string
	hostToken         string
	provisioningToken string
	hostSigningKey    ed25519.PrivateKey
	adminToken        string
	hostID            string
	devices           []string
	tokens            []string
	restartAccess     string
	stopAccess        string
	startAccess       string
	accessContainer   string
}

// requiredEnv returns a required acceptance setting. A missing restart command
// is a configuration failure, never a skip: the deployment suite exists to
// exercise restarts, so a run without them proves nothing.
func requiredEnv(t *testing.T, key string) string {
	t.Helper()
	value := strings.TrimSpace(os.Getenv(key))
	if value == "" {
		t.Fatalf("%s is required for the deployment acceptance suite; see docs/testing.md#deployment-acceptance", key)
	}
	return value
}

func newStack(t *testing.T) *stack {
	t.Helper()
	if os.Getenv("WHALEREIN_ACCEPTANCE") != "1" {
		t.Skip("set WHALEREIN_ACCEPTANCE=1 with the Compose stack running")
	}
	get := func(key, fallback string) string {
		if value := os.Getenv(key); value != "" {
			return value
		}
		return fallback
	}
	unique := fmt.Sprintf("%d", time.Now().UnixNano())
	hostID := "accept-host-" + unique
	s := &stack{
		root:         t,
		wsAddr:       get("WHALEREIN_ACCEPTANCE_WS", "127.0.0.1:8080"),
		accessURL:    get("WHALEREIN_ACCEPTANCE_ACCESS", "http://127.0.0.1:8080"),
		databasePath: databasePath(t),
		// The shared provisioning token is a required legacy configuration key
		// but no longer authenticates a Standalone Host. It is kept only so the
		// log-scan case can prove it never reaches a log.
		provisioningToken: get("WHALEREIN_HOST_PROVISIONING_TOKEN", "dev-host-token"),
		hostSigningKey:    newHostSigningKey(t),
		adminToken:        get("WHALEREIN_ADMIN_TOKEN", "dev-admin-token"),
		hostID:            hostID,
		restartAccess:     requiredEnv(t, "WHALEREIN_ACCEPTANCE_RESTART_ACCESS"),
		stopAccess:        get("WHALEREIN_ACCEPTANCE_STOP_ACCESS", ""),
		startAccess:       get("WHALEREIN_ACCEPTANCE_START_ACCESS", ""),
		accessContainer:   get("WHALEREIN_ACCEPTANCE_ACCESS_CONTAINER", "whalerein-access"),
	}
	s.devices = []string{"accept-device-a-" + unique, "accept-device-b-" + unique}
	s.tokens = []string{"acceptance-device-a-" + unique, "acceptance-device-b-" + unique}
	s.withStoppedDatabase(t, func(db *sql.DB) {
		seedGrant(t, db, hostID, s.devices[0], s.tokens[0])
		seedGrant(t, db, hostID, s.devices[1], s.tokens[1])
	})
	s.enrollHost(t)
	return s
}

// withStoppedDatabase stops Access, opens the node database on the host, runs
// the callback and starts Access again.
//
// Access holds the only live SQLite connection. Opening the same WAL database
// from the host while Access serves it is not portable: a Docker Desktop bind
// mount does not share the WAL index memory across the VM boundary, so a host
// write can stay invisible to the container until it reopens. Every host-side
// read or write therefore happens with Access stopped, which is also how an
// operator would inspect the file.
func (s *stack) withStoppedDatabase(t *testing.T, fn func(db *sql.DB)) {
	t.Helper()
	stop := requireConfig(t, "WHALEREIN_ACCEPTANCE_STOP_ACCESS", s.stopAccess)
	start := requireConfig(t, "WHALEREIN_ACCEPTANCE_START_ACCESS", s.startAccess)
	if _, err := runCommand(t, stop); err != nil {
		t.Fatalf("stop Access for database access: %v", err)
	}
	// A failed assertion must not leave the stack stopped for the next case.
	defer runCommandBestEffort(start)
	func() {
		db := openDatabase(t, s.databasePath)
		defer db.Close()
		fn(db)
	}()
	if _, err := runCommand(t, start); err != nil {
		t.Fatalf("start Access after database access: %v", err)
	}
	waitReady(t, s.accessURL)
}

func (s *stack) hostClient(t *testing.T) *wsClient {
	c := &wsClient{}
	c.connect(t, s.wsAddr, "whalerein-host-"+s.hostID, "host:"+s.hostID, s.hostToken)
	s.root.Cleanup(c.close)

	// Announce readiness after subscribing, as the Host runtime does on each connection.
	if err := c.subscribe(t, hostChannel(s.hostID, "request")); err != nil {
		t.Fatalf("host request subscription: %v", err)
	}
	result, err := proto.Marshal(hostReadyResult(t, s.hostID, s.hostSigningKey))
	if err != nil {
		t.Fatalf("encode HostReady result: %v", err)
	}
	if err := c.publish(t, hostChannel(s.hostID, "result"), result); err != nil {
		t.Fatalf("publish HostReady: %v", err)
	}
	return c
}

// enrollHost mints one one-time enrollment code through the Access container's
// loopback admin CLI and redeems it over the public enrollment endpoint with the
// harness Host identity. The returned per-Host relay credential is the only
// credential Access accepts for a Standalone Host; the shared provisioning token
// is not. The credential is cached so reconnections reuse it.
func (s *stack) enrollHost(t *testing.T) {
	t.Helper()
	if s.hostToken != "" {
		return
	}
	code := parseEnrollmentURI(t, mintEnrollmentViaContainer(t, s.accessContainer))
	s.hostToken = redeemEnrollment(t, code, s.hostID, "WhaleRein acceptance Host", "linux", s.hostSigningKey)
}

func newHostSigningKey(t *testing.T) ed25519.PrivateKey {
	t.Helper()
	_, private, err := ed25519.GenerateKey(nil)
	if err != nil {
		t.Fatalf("generate fixture Host identity: %v", err)
	}
	return private
}

func hostReadyResult(t *testing.T, hostID string, signingKey ed25519.PrivateKey) *whalereinv1.HostResult {
	t.Helper()
	now := time.Now()
	signingPublicKey := signingKey.Public().(ed25519.PublicKey)
	pqKey := testfixture.PQKey(signingPublicKey)
	summary := routeproof.Summary{AuthorityID: hostID, AtUnixMs: now.UnixMilli()}
	message := routeproof.Canonical("", "", hostID, "", "", "", 0, pqKey, now, summary)
	signature := testfixture.Sign(signingKey, []byte(message))
	ready, err := proto.Marshal(&whalereinv1.HostReady{
		HostId:                   hostID,
		AuthorityId:              summary.AuthorityID,
		ConnectedAtUnixMs:        now.UnixMilli(),
		SummaryAtUnixMs:          summary.AtUnixMs,
		RouteSignedAtUnixMs:      now.UnixMilli(),
		RouteSignature:           signature[:ed25519.SignatureSize],
		RoutePqSignature:         signature[ed25519.SignatureSize:],
		IdentityEd25519PublicKey: signingPublicKey,
		IdentityPqPublicKey:      pqKey,
		Receive:                  acceptanceAdvertisement(1),
		RelayVersion:             relayEpochV6,
	})
	if err != nil {
		t.Fatalf("encode HostReady: %v", err)
	}
	return &whalereinv1.HostResult{
		HostId:            hostID,
		Status:            whalereinv1.OnlineStatus_succeeded,
		ResultBody:        ready,
		CompletedAtUnixMs: now.UnixMilli(),
		ProtocolVersion:   1,
		RelayVersion:      relayEpochV6,
	}
}

func (s *stack) deviceClient(t *testing.T, index int) *wsClient {
	c := &wsClient{}
	device := s.devices[index]
	c.connect(t, s.wsAddr, "whalerein-device-"+device, "device:"+device, s.tokens[index])
	s.root.Cleanup(c.close)
	// A Device holds the same scoped subscriptions the Core owns: event,
	// result notice, query reply and the derived live preview.
	for _, suffix := range []string{"event", "notice", "reply", "live"} {
		if err := c.subscribe(t, deviceChannel(s.hostID, device, suffix)); err != nil {
			t.Fatalf("device %s subscription: %v", suffix, err)
		}
	}
	return c
}

func (s *stack) request(t *testing.T, method, path, token string) (int, []byte) {
	t.Helper()
	request, err := http.NewRequest(method, s.accessURL+path, nil)
	if err != nil {
		t.Fatal(err)
	}
	request.Header.Set("Authorization", "Bearer "+token)
	client := &http.Client{Timeout: 10 * time.Second}
	response, err := client.Do(request)
	if err != nil {
		t.Fatalf("%s %s: %v", method, path, err)
	}
	defer response.Body.Close()
	body, _ := io.ReadAll(response.Body)
	return response.StatusCode, body
}

func (s *stack) hostOnline(t *testing.T, index int) bool {
	t.Helper()
	status, body := s.request(t, http.MethodGet, "/v1/hosts", s.tokens[index])
	if status != http.StatusOK {
		t.Fatalf("hosts status %d", status)
	}
	var payload struct {
		Hosts []struct {
			HostID string `json:"hostId"`
			Online bool   `json:"online"`
		} `json:"hosts"`
	}
	if err := json.Unmarshal(body, &payload); err != nil {
		t.Fatalf("hosts decode: %v", err)
	}
	for _, host := range payload.Hosts {
		if host.HostID == s.hostID {
			return host.Online
		}
	}
	return false
}

func (s *stack) waitOnline(t *testing.T, index int, want bool) bool {
	t.Helper()
	// A lost transition is repaired by the next presence observation.
	deadline := time.Now().Add(90 * time.Second)
	for time.Now().Before(deadline) {
		if s.hostOnline(t, index) == want {
			return true
		}
		time.Sleep(200 * time.Millisecond)
	}
	return false
}

func (s *stack) metrics(t *testing.T, names ...string) map[string]float64 {
	t.Helper()
	status, body := s.request(t, http.MethodGet, "/metrics", s.adminToken)
	if status != http.StatusOK {
		t.Fatalf("metrics status = %d, want 200", status)
	}
	values := make(map[string]float64)
	for _, line := range strings.Split(string(body), "\n") {
		fields := strings.Fields(line)
		if len(fields) != 2 {
			continue
		}
		if value, err := strconv.ParseFloat(fields[1], 64); err == nil {
			values[fields[0]] = value
		}
	}
	for _, name := range names {
		if _, ok := values[name]; !ok {
			t.Fatalf("metrics response is missing %s", name)
		}
	}
	return values
}

func runCommand(t *testing.T, command string) (time.Duration, error) {
	t.Helper()
	if strings.TrimSpace(command) == "" {
		t.Fatal("command not configured; the deployment acceptance suite does not skip restart work")
	}
	parts := strings.Fields(command)
	if len(parts) == 0 {
		t.Fatal("command not configured; the deployment acceptance suite does not skip restart work")
	}
	started := time.Now()
	commandProcess := exec.Command(parts[0], parts[1:]...)
	commandProcess.Dir = repositoryRoot()
	output, err := commandProcess.CombinedOutput()
	elapsed := time.Since(started)
	if err != nil {
		return elapsed, fmt.Errorf("%q: %w (%s)", command, err, output)
	}
	return elapsed, nil
}

func restart(t *testing.T, command string) {
	t.Helper()
	if _, err := runCommand(t, command); err != nil {
		t.Fatalf("restart: %v", err)
	}
}

func waitReady(t *testing.T, accessURL string) {
	t.Helper()
	deadline := time.Now().Add(60 * time.Second)
	for time.Now().Before(deadline) {
		response, err := http.Get(accessURL + "/readyz")
		if err == nil {
			response.Body.Close()
			if response.StatusCode == http.StatusOK {
				return
			}
		}
		time.Sleep(500 * time.Millisecond)
	}
	t.Fatal("Access did not become ready")
}

// relayEpochV6 is the only relay contract Access admits (proto/v1/WIRE.md).
const relayEpochV6 uint32 = 6

// acceptanceAdvertisement is the Host receive budget Access requires on
// readiness; values mirror the packaged default transport profile.
func acceptanceAdvertisement(generation uint64) *whalereinv1.ReceiveAdvertisement {
	return &whalereinv1.ReceiveAdvertisement{
		Profile: whalereinv1.TransportProfile_TRANSPORT_PROFILE_DEFAULT,
		Budget: &whalereinv1.TransportBudget{
			PacketBytes: 65536, EnvelopeBytes: 16 << 20,
			BulkConcurrency: 4, ReservedBytes: 32 << 20,
			TransferTimeoutMs: 120000,
		},
		ConnectionGeneration: generation,
		RelayVersion:         relayEpochV6,
	}
}

func eventPayload(hostID, deviceID string) []byte {
	envelope := &whalereinv1.EventEnvelope{
		HostId:          hostID,
		DeviceId:        deviceID,
		ChannelId:       "acceptance",
		Nonce:           []byte("nonce-acceptance"),
		Ciphertext:      []byte("ciphertext-acceptance"),
		TraceId:         "acceptance",
		CreatedAtUnixMs: time.Now().UnixMilli(),
		RelayVersion:    relayEpochV6,
	}
	encoded, err := proto.Marshal(envelope)
	if err != nil {
		panic(err)
	}
	return encoded
}

func min(left, right int) int {
	if left < right {
		return left
	}
	return right
}
