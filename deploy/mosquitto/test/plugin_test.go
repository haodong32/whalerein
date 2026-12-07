//go:build mosquitto

// Package mosquittotest exercises the WhaleRein Mosquitto plugin against a real
// broker process. It is the native feasibility fixture for the
// replace-emqx-with-mosquitto change and stays opt-in because it needs the
// pinned Mosquitto headers and broker binary.
//
// Run with:
//
//	MOSQUITTO_BIN=$(command -v mosquitto) \
//	MOSQUITTO_INCLUDE=$(brew --prefix)/include \
//	go test -tags mosquitto ./deploy/mosquitto/test -v
package mosquittotest

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/eclipse/paho.golang/packets"
	"github.com/eclipse/paho.golang/paho"
)

type client struct {
	id     string
	conn   net.Conn
	paho   *paho.Client
	msgs   chan paho.PublishReceived
	closed chan struct{}
}

func (c *client) close() {
	if c.paho != nil {
		_ = c.paho.Disconnect(&paho.Disconnect{ReasonCode: 0})
	}
	if c.conn != nil {
		_ = c.conn.Close()
	}
}

func dial(t *testing.T, address, id, username, password string) (*client, *paho.Connack, error) {
	t.Helper()
	return dialWith(t, address, id, username, password, nil)
}

func dialWithRetainedWill(t *testing.T, address, id, username, password, willTopic string, willPayload []byte, retain bool) (*client, *paho.Connack, error) {
	t.Helper()
	return dialWith(t, address, id, username, password, &paho.WillMessage{
		Retain: retain, QoS: 1, Topic: willTopic, Payload: willPayload,
	})
}

func dialWith(t *testing.T, address, id, username, password string, will *paho.WillMessage) (*client, *paho.Connack, error) {
	t.Helper()
	return dialWithSettings(t, address, id, username, password, will, false)
}

func dialWithSettings(t *testing.T, address, id, username, password string, will *paho.WillMessage, manualAck bool) (*client, *paho.Connack, error) {
	t.Helper()
	conn, err := net.DialTimeout("tcp", address, 5*time.Second)
	if err != nil {
		return nil, nil, err
	}
	c := &client{id: id, conn: conn, msgs: make(chan paho.PublishReceived, 64), closed: make(chan struct{})}
	c.paho = paho.NewClient(paho.ClientConfig{
		ClientID:                   id,
		Conn:                       packets.NewThreadSafeConn(conn),
		EnableManualAcknowledgment: manualAck,
		OnPublishReceived: []func(paho.PublishReceived) (bool, error){
			func(received paho.PublishReceived) (bool, error) {
				select {
				case c.msgs <- received:
				default:
				}
				return true, nil
			},
		},
		OnClientError: func(err error) { close(c.closed) },
	})
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	connect := &paho.Connect{
		ClientID:     id,
		CleanStart:   true,
		KeepAlive:    30,
		UsernameFlag: username != "",
		Username:     username,
		PasswordFlag: password != "",
		Password:     []byte(password),
		WillMessage:  will,
	}
	if manualAck {
		maximum := uint16(1)
		connect.Properties = &paho.ConnectProperties{ReceiveMaximum: &maximum}
	}
	connack, err := c.paho.Connect(ctx, connect)
	if err != nil {
		c.close()
		return c, connack, err
	}
	if connack.ReasonCode != 0 {
		c.close()
		return c, connack, fmt.Errorf("connack reason %d", connack.ReasonCode)
	}
	return c, connack, nil
}

func (c *client) publish(t *testing.T, topic string, payload []byte) error {
	t.Helper()
	return c.publishPacket(t, topic, payload, false)
}

func (c *client) publishRetained(t *testing.T, topic string, payload []byte) error {
	t.Helper()
	return c.publishPacket(t, topic, payload, true)
}

func (c *client) publishPacket(t *testing.T, topic string, payload []byte, retain bool) error {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	response, err := c.paho.Publish(ctx, &paho.Publish{Topic: topic, QoS: 1, Payload: payload, Retain: retain})
	if err != nil {
		return err
	}
	if response != nil && response.ReasonCode >= 0x80 {
		return fmt.Errorf("publish rejected with reason %d", response.ReasonCode)
	}
	return nil
}

func (c *client) subscribe(t *testing.T, filter string) error {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	suback, err := c.paho.Subscribe(ctx, &paho.Subscribe{
		Subscriptions: []paho.SubscribeOptions{{Topic: filter, QoS: 1}},
	})
	if err != nil {
		return err
	}
	for _, reason := range suback.Reasons {
		if reason >= 0x80 {
			return fmt.Errorf("subscribe rejected with reason %d", reason)
		}
	}
	return nil
}

func (c *client) next(t *testing.T, topicPrefix string) []byte {
	t.Helper()
	deadline := time.After(5 * time.Second)
	for {
		select {
		case received := <-c.msgs:
			if strings.HasPrefix(received.Packet.Topic, topicPrefix) {
				return received.Packet.Payload
			}
		case <-deadline:
			t.Fatalf("no message on %q", topicPrefix)
		}
	}
}

type authPolicy struct {
	mu       sync.Mutex
	ready    bool
	bodies   map[string]string
	fail     bool
	requests int
}

func newAuthPolicy() *authPolicy {
	return &authPolicy{ready: true, bodies: map[string]string{}}
}

func (p *authPolicy) count() int {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.requests
}

func (p *authPolicy) set(username, body string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	p.bodies[username] = body
}

func (p *authPolicy) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if err := r.ParseForm(); err != nil {
		http.Error(w, "bad form", http.StatusBadRequest)
		return
	}
	if r.Header.Get("X-WhaleRein-Internal-Token") != "test-internal-token" {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
		return
	}
	username := r.FormValue("username")
	p.mu.Lock()
	p.requests++
	body, ok := p.bodies[username]
	ready, fail := p.ready, p.fail
	p.mu.Unlock()
	if fail {
		http.Error(w, "unavailable", http.StatusServiceUnavailable)
		return
	}
	if !ok {
		fmt.Fprint(w, "whalerein/1\ndeny unauthorized\n")
		return
	}
	if !ready {
		fmt.Fprint(w, "whalerein/1\ndeny unavailable\n")
		return
	}
	fmt.Fprint(w, body)
}

func freePort(t *testing.T) int {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("reserve port: %v", err)
	}
	defer listener.Close()
	return listener.Addr().(*net.TCPAddr).Port
}

type broker struct {
	address string
	process *exec.Cmd
	dir     string
}

func (b *broker) stop() {
	if b.process == nil || b.process.Process == nil {
		return
	}
	_ = b.process.Process.Signal(os.Interrupt)
	done := make(chan struct{})
	go func() { _ = b.process.Wait(); close(done) }()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		_ = b.process.Process.Kill()
	}
}

func startBroker(t *testing.T, port int, authURL string, ttl time.Duration) *broker {
	t.Helper()
	b := startBrokerWithoutPolicy(t, port, authURL, ttl)
	control := controlClientID(t, b, "whalerein-access-bootstrap")
	sendControl(t, control, "bootstrap", "ping", "")
	control.close()
	return b
}

func startBrokerWithoutPolicy(t *testing.T, port int, authURL string, ttl time.Duration) *broker {
	t.Helper()
	binary := os.Getenv("MOSQUITTO_BIN")
	if binary == "" {
		path, err := exec.LookPath("mosquitto")
		if err != nil {
			t.Skip("mosquitto broker binary not available; set MOSQUITTO_BIN")
		}
		binary = path
	}
	dir := t.TempDir()
	passwordPath := filepath.Join(dir, "access-password")
	if err := os.WriteFile(passwordPath, []byte("bootstrap-password\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	tokenPath := filepath.Join(dir, "internal-token")
	if err := os.WriteFile(tokenPath, []byte("test-internal-token\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	pluginFile := pluginPath(t)
	config := fmt.Sprintf(`per_listener_settings false
allow_anonymous false
persistence false
retain_available false
max_packet_size 1048576
sys_interval 0
listener %d 127.0.0.1
plugin %s
plugin_opt_access_username access
plugin_opt_access_password_file %s
plugin_opt_access_auth_url %s
plugin_opt_access_auth_token_file %s
plugin_opt_auth_timeout_ms 500
plugin_opt_auth_workers 4
plugin_opt_policy_ttl_ms %d
log_dest stdout
log_type debug
log_type notice
`,
		port, pluginFile, passwordPath, authURL, tokenPath, ttl.Milliseconds())
	configPath := filepath.Join(dir, "mosquitto.conf")
	if err := os.WriteFile(configPath, []byte(config), 0o600); err != nil {
		t.Fatal(err)
	}
	command := exec.Command(binary, "-c", configPath)
	command.Stdout = os.Stdout
	command.Stderr = os.Stderr
	if err := command.Start(); err != nil {
		t.Fatalf("start mosquitto: %v", err)
	}
	b := &broker{address: fmt.Sprintf("127.0.0.1:%d", port), process: command, dir: dir}
	t.Cleanup(b.stop)
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		conn, err := net.DialTimeout("tcp", b.address, 100*time.Millisecond)
		if err == nil {
			_ = conn.Close()
			return b
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Fatalf("mosquitto did not listen on %s", b.address)
	return nil
}

var (
	pluginOnce sync.Once
	plugin     string
	pluginErr  error
)

func pluginPath(t *testing.T) string {
	t.Helper()
	pluginOnce.Do(func() {
		include := os.Getenv("MOSQUITTO_INCLUDE")
		if include == "" {
			if _, err := os.Stat("/opt/homebrew/include/mosquitto/broker_plugin.h"); err == nil {
				include = "/opt/homebrew/include"
			} else {
				include = "/usr/include"
			}
		}
		dir, err := os.Getwd()
		if err != nil {
			pluginErr = err
			return
		}
		pluginDir := filepath.Join(dir, "..", "plugin")
		command := exec.Command("make", "-C", pluginDir, "MOSQUITTO_INCLUDE="+include)
		command.Stdout = os.Stdout
		command.Stderr = os.Stderr
		if err := command.Run(); err != nil {
			pluginErr = fmt.Errorf("build plugin: %w", err)
			return
		}
		plugin = filepath.Join(pluginDir, "whalerein.so")
	})
	if pluginErr != nil {
		t.Fatal(pluginErr)
	}
	return plugin
}

func hostPolicyFor(revision uint64, host string) string {
	return fmt.Sprintf(`whalerein/1
ok
kind host
host %s
revision %d
ready 1
acl subscribe %d - whalerein/v1/h/%s/request
acl read %d - whalerein/v1/h/%s/request
acl write %d - whalerein/v1/h/%s/result
acl write %d - whalerein/v1/h/%s/event
acl write %d - whalerein/v1/h/%s/live
acl subscribe %d - whalerein/v1/h/%s/presence
acl read %d - whalerein/v1/h/%s/presence
`, host, revision, revision, host, revision, host, revision, host, revision, host, revision, host, revision, host, revision, host)
}

func hostPolicy(revision uint64) string { return hostPolicyFor(revision, "host1") }

// devicePolicyFor builds one device policy with live grants for each host,
// modelling one device identity authorized by several Hosts on one connection.
func devicePolicyFor(revision uint64, hosts ...string) string {
	builder := fmt.Sprintf(`whalerein/1
ok
kind device
device dev1
revision %d
ready 1
will whalerein/v1/presence/device/dev1
`, revision)
	for _, host := range hosts {
		builder += fmt.Sprintf(`acl subscribe %d %s whalerein/v1/h/%s/d/dev1/event
acl read %d %s whalerein/v1/h/%s/d/dev1/event
acl subscribe %d %s whalerein/v1/h/%s/d/dev1/notice
acl read %d %s whalerein/v1/h/%s/d/dev1/notice
acl subscribe %d %s whalerein/v1/h/%s/d/dev1/live
acl read %d %s whalerein/v1/h/%s/d/dev1/live
acl write %d %s whalerein/v1/h/%s/d/dev1/ready
`, revision, host, host, revision, host, host,
			revision, host, host, revision, host, host,
			revision, host, host, revision, host, host,
			revision, host, host)
	}
	builder += fmt.Sprintf(`acl write %d - whalerein/v1/presence/device/dev1
`, revision)
	return builder
}

func devicePolicy(revision uint64) string {
	return fmt.Sprintf(`whalerein/1
ok
kind device
device dev1
revision %d
ready 1
will whalerein/v1/presence/device/dev1
acl subscribe %d host1 whalerein/v1/h/host1/d/dev1/event
acl read %d host1 whalerein/v1/h/host1/d/dev1/event
acl subscribe %d host1 whalerein/v1/h/host1/d/dev1/notice
acl read %d host1 whalerein/v1/h/host1/d/dev1/notice
acl subscribe %d host1 whalerein/v1/h/host1/d/dev1/live
acl read %d host1 whalerein/v1/h/host1/d/dev1/live
acl write %d host1 whalerein/v1/h/host1/d/dev1/ready
acl write %d host1 whalerein/v1/presence/device/dev1
`, revision, revision, revision, revision, revision, revision, revision, revision, revision)
}

func controlClient(t *testing.T, b *broker) *client {
	return controlClientID(t, b, "whalerein-access")
}

func controlClientID(t *testing.T, b *broker, id string) *client {
	t.Helper()
	c, _, err := dial(t, b.address, id, "access", "bootstrap-password")
	if err != nil {
		t.Fatalf("access connect: %v", err)
	}
	if err := c.subscribe(t, "whalerein/v1/control/reply"); err != nil {
		t.Fatalf("subscribe reply: %v", err)
	}
	if err := c.subscribe(t, "whalerein/v1/control/events"); err != nil {
		t.Fatalf("subscribe events: %v", err)
	}
	t.Cleanup(c.close)
	return c
}

func sendControl(t *testing.T, control *client, id, op, fields string) map[string]string {
	t.Helper()
	payload := fmt.Sprintf("whalerein/1\nid %s\nop %s\n%s", id, op, fields)
	if err := control.publish(t, "$CONTROL/whalerein/v1", []byte(payload)); err != nil {
		t.Fatalf("control %s: %v", op, err)
	}
	deadline := time.After(5 * time.Second)
	for {
		select {
		case received := <-control.msgs:
			if received.Packet.Topic != "whalerein/v1/control/reply" {
				continue
			}
			lines := strings.Split(string(received.Packet.Payload), "\n")
			fields := map[string]string{}
			for _, line := range lines[1:] {
				key, value, ok := strings.Cut(line, " ")
				if !ok {
					if line != "" {
						fields[line] = "1"
					}
					continue
				}
				fields[key] = value
			}
			if fields["id"] != id {
				t.Fatalf("reply id %q, want %q", fields["id"], id)
			}
			if _, ok := fields["ok"]; !ok {
				t.Fatalf("control %s failed: %s", op, string(received.Packet.Payload))
			}
			return fields
		case <-deadline:
			t.Fatalf("no reply for control %s", op)
		}
	}
}

func (c *client) expectNoMessage(t *testing.T, topicPrefix string, window time.Duration) {
	t.Helper()
	deadline := time.After(window)
	for {
		select {
		case received := <-c.msgs:
			if strings.HasPrefix(received.Packet.Topic, topicPrefix) {
				t.Fatalf("unexpected message on %q: %s", topicPrefix, received.Packet.Payload)
			}
		case <-deadline:
			return
		}
	}
}

func waitFor(t *testing.T, timeout time.Duration, condition func() bool) bool {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if condition() {
			return true
		}
		time.Sleep(20 * time.Millisecond)
	}
	return false
}

func TestWillCannotPublishOutsideItsPolicy(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 3*time.Second)
	host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("host connect: %v", err)
	}
	defer host.close()
	if err := host.subscribe(t, "whalerein/v1/h/host1/request"); err != nil {
		t.Fatalf("request subscribe: %v", err)
	}
	// The Device has no write grant on the Host result lane. A non-retained
	// Will must not become an ACL bypass on abrupt disconnect.
	device, _, err := dialWithRetainedWill(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token",
		"whalerein/v1/h/host1/request", []byte("forged-request"), false)
	if err != nil {
		t.Fatalf("device connect with foreign will: %v", err)
	}
	_ = device.conn.Close()
	host.expectNoMessage(t, "whalerein/v1/h/host1/request", 700*time.Millisecond)
}

func TestRetainedWillIsDenied(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 3*time.Second)
	control := controlClient(t, b)
	if err := control.subscribe(t, "whalerein/v1/presence/device/dev1"); err != nil {
		t.Fatalf("presence subscribe: %v", err)
	}
	device, connack, err := dialWithRetainedWill(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token",
		"whalerein/v1/presence/device/dev1", []byte("offline"), true)
	if err != nil {
		// MQTT 5 refuses a retained Will when retain is unavailable. Any other
		// refusal would mean the fixture, not the policy, rejected the connect.
		if connack != nil && connack.ReasonCode != 0x9a {
			t.Fatalf("retained will connack reason = %d, want 0x9a", connack.ReasonCode)
		}
		return
	}
	// Drop the connection without DISCONNECT so the broker publishes the Will.
	_ = device.conn.Close()
	select {
	case received := <-control.msgs:
		t.Fatalf("retained Will was accepted and delivered: %q", received.Packet.Payload)
	case <-time.After(700 * time.Millisecond):
	}
}

func TestRetainedRelayPublishIsDenied(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 3*time.Second)
	host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("host connect: %v", err)
	}
	defer host.close()
	device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
	if err != nil {
		t.Fatalf("device connect: %v", err)
	}
	defer device.close()

	// Relay topics carry one live message. A retained PUBLISH would make the
	// broker replay it to a future subscriber (a reconnecting Host or Device),
	// so the broker must reject it at the authenticated ingress.
	if err := host.publishRetained(t, "whalerein/v1/h/host1/result", []byte("stale-result")); err == nil {
		t.Fatal("retained host result was accepted")
	}
	if err := device.publishRetained(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("whalerein/1")); err == nil {
		t.Fatal("retained device ready was accepted")
	}
}

func TestNativeBrokerCapabilities(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 3*time.Second)
	control := controlClient(t, b)

	t.Run("bootstrap_identity_authenticates_without_access_http", func(t *testing.T) {
		_, connack, err := dial(t, b.address, "whalerein-access-2", "access", "bootstrap-password")
		if err != nil {
			t.Fatalf("bootstrap connect: %v", err)
		}
		if connack.ReasonCode != 0 {
			t.Fatalf("bootstrap connack %d", connack.ReasonCode)
		}
		if _, _, err := dial(t, b.address, "whalerein-access-3", "access", "wrong-password"); err == nil {
			t.Fatal("wrong bootstrap password accepted")
		}
	})

	t.Run("deferred_connect_authentication", func(t *testing.T) {
		started := time.Now()
		host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect: %v", err)
		}
		defer host.close()
		if elapsed := time.Since(started); elapsed > 2*time.Second {
			t.Fatalf("deferred authentication took %s", elapsed)
		}
	})

	t.Run("acl_write_subscribe_read", func(t *testing.T) {
		host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect: %v", err)
		}
		defer host.close()
		if err := host.publish(t, "whalerein/v1/h/host1/result", []byte("ok")); err != nil {
			t.Fatalf("allowed publish: %v", err)
		}
		if err := host.publish(t, "whalerein/v1/h/host1/live", []byte("preview")); err != nil {
			t.Fatalf("host live publish: %v", err)
		}
		if err := host.publish(t, "whalerein/v1/h/host1/d/dev1/live", []byte("preview")); err == nil {
			t.Fatal("host device live publish accepted")
		}
		if err := host.publish(t, "whalerein/v1/h/other/result", []byte("x")); err == nil {
			t.Fatal("foreign topic publish accepted")
		}
		if err := host.publish(t, "whalerein/v1/h/host1/request", []byte("x")); err == nil {
			t.Fatal("unauthorized direction accepted")
		}
		if err := host.subscribe(t, "whalerein/v1/h/other/request"); err == nil {
			t.Fatal("foreign subscription accepted")
		}
		if err := host.subscribe(t, "whalerein/v1/h/host1/request"); err != nil {
			t.Fatalf("own subscription: %v", err)
		}
	})

	t.Run("device_subscribe_and_delivery", func(t *testing.T) {
		host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect: %v", err)
		}
		defer host.close()
		device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
		if err != nil {
			t.Fatalf("device connect: %v", err)
		}
		defer device.close()
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/event"); err != nil {
			t.Fatalf("device subscribe: %v", err)
		}
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/live"); err != nil {
			t.Fatalf("device live subscribe: %v", err)
		}
		if err := control.publish(t, "whalerein/v1/h/host1/d/dev1/event", []byte("payload")); err != nil {
			t.Fatalf("event publish: %v", err)
		}
		if got := string(device.next(t, "whalerein/v1/h/host1/d/dev1/event")); got != "payload" {
			t.Fatalf("delivered %q", got)
		}
		if err := control.publish(t, "whalerein/v1/h/host1/d/dev1/live", []byte("preview")); err != nil {
			t.Fatalf("live publish: %v", err)
		}
		if got := string(device.next(t, "whalerein/v1/h/host1/d/dev1/live")); got != "preview" {
			t.Fatalf("delivered live %q", got)
		}
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev2/event"); err == nil {
			t.Fatal("foreign device subscription accepted")
		}
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev2/live"); err == nil {
			t.Fatal("foreign device live subscription accepted")
		}
		if err := device.publish(t, "whalerein/v1/presence/device/dev2", []byte("{}")); err == nil {
			t.Fatal("foreign will topic publish accepted")
		}
		// The ready advertisement is the only Device transport publication; the
		// retired acknowledgement topic is denied.
		if err := device.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("whalerein/1")); err != nil {
			t.Fatalf("device ready publish: %v", err)
		}
		if err := device.publish(t, "whalerein/v1/h/host1/d/dev1/ack", []byte("x")); err == nil {
			t.Fatal("retired device acknowledgement accepted")
		}
	})

	t.Run("access_relay_topics", func(t *testing.T) {
		// Access publishes the device notice and live topics and subscribes to
		// device advertisements and host live previews. The internal Access
		// identity is trusted by the plugin and is not subject to its own ACL
		// array; external principals are checked against their installed policy.
		if err := control.publish(t, "whalerein/v1/h/host1/d/dev1/notice", []byte("notice")); err != nil {
			t.Fatalf("access notice publish: %v", err)
		}
		if err := control.subscribe(t, "whalerein/v1/h/+/d/+/ready"); err != nil {
			t.Fatalf("access ready subscribe: %v", err)
		}
		if err := control.subscribe(t, "whalerein/v1/h/+/live"); err != nil {
			t.Fatalf("access host live subscribe: %v", err)
		}
		if err := control.publish(t, "whalerein/v1/h/host1/d/dev1/live", []byte("preview")); err != nil {
			t.Fatalf("access device live publish: %v", err)
		}
	})

	t.Run("probe_denied_everywhere", func(t *testing.T) {
		policy.set("probe:host1", "whalerein/1\nok\nkind probe\nrevision 1\nready 1\n")
		probe, _, err := dial(t, b.address, "whalerein-probe-00000000000000000000000000000001", "probe:host1", "host-token")
		if err != nil {
			t.Fatalf("probe connect: %v", err)
		}
		defer probe.close()
		if err := probe.publish(t, "whalerein/v1/h/host1/result", []byte("x")); err == nil {
			t.Fatal("probe publish accepted")
		}
		if err := probe.subscribe(t, "whalerein/v1/h/host1/request"); err == nil {
			t.Fatal("probe subscribe accepted")
		}
	})

	t.Run("snapshot_and_presence_notifications", func(t *testing.T) {
		host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect: %v", err)
		}
		defer host.close()
		// Drain connect notifications and then snapshot.
		time.Sleep(100 * time.Millisecond)
		for len(control.msgs) > 0 {
			<-control.msgs
		}
		fields := sendControl(t, control, "snap-1", "snapshot", "")
		if _, ok := fields["seq"]; !ok {
			t.Fatalf("snapshot without seq: %v", fields)
		}
		host.close()
		payment := control.next(t, "whalerein/v1/control/events")
		if !strings.Contains(string(payment), "event disconnected") || !strings.Contains(string(payment), "whalerein-host-host1") {
			t.Fatalf("disconnect notification: %s", payment)
		}
	})

	t.Run("control_policy_update_and_kick", func(t *testing.T) {
		device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
		if err != nil {
			t.Fatalf("device connect: %v", err)
		}
		defer device.close()
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/event"); err != nil {
			t.Fatalf("device subscribe: %v", err)
		}
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/live"); err != nil {
			t.Fatalf("device live subscribe: %v", err)
		}
		fields := sendControl(t, control, "deny-1", "deny",
			"device dev1\ngeneration 2\nhost host1\nkick 1\n")
		if _, ok := fields["applied_generation"]; !ok {
			t.Fatalf("deny reply: %v", fields)
		}
		if waitFor(t, 3*time.Second, func() bool {
			select {
			case <-device.closed:
				return true
			default:
				return false
			}
		}) {
			return
		}
		// A broker that closes without OnClientError still fails writes.
		if err := device.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("x")); err == nil {
			t.Fatal("revoked connection still publishes")
		}
	})

	t.Run("policy_validity_expires_without_confirmation", func(t *testing.T) {
		policy.set("host:host1", hostPolicy(5))
		host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect: %v", err)
		}
		defer host.close()
		if err := host.publish(t, "whalerein/v1/h/host1/result", []byte("ok")); err != nil {
			t.Fatalf("fresh publish: %v", err)
		}
		time.Sleep(3500 * time.Millisecond)
		if err := host.publish(t, "whalerein/v1/h/host1/result", []byte("stale")); err == nil {
			t.Fatal("stale policy still authorized delivery")
		}
		fields := sendControl(t, control, "ping-2", "ping", "revision 5\n")
		if _, ok := fields["ok"]; !ok {
			t.Fatalf("ping failed: %v", fields)
		}
	})

	t.Run("unauthorized_will_is_denied", func(t *testing.T) {
		sendControl(t, control, "ping-will", "ping", "revision 0\n")
		if err := control.subscribe(t, "whalerein/v1/presence/device/dev2"); err != nil {
			t.Fatalf("subscribe will topic: %v", err)
		}
		conn, err := net.DialTimeout("tcp", b.address, 5*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		c := &client{id: "whalerein-device-dev1", conn: conn, msgs: make(chan paho.PublishReceived, 4)}
		c.paho = paho.NewClient(paho.ClientConfig{ClientID: c.id, Conn: packets.NewThreadSafeConn(conn)})
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		connack, err := c.paho.Connect(ctx, &paho.Connect{
			ClientID:     c.id,
			CleanStart:   true,
			KeepAlive:    30,
			UsernameFlag: true,
			Username:     "device:dev1",
			PasswordFlag: true,
			Password:     []byte("device-token"),
			WillMessage:  &paho.WillMessage{Topic: "whalerein/v1/presence/device/dev2", Payload: []byte("{}"), QoS: 1},
		})
		if err != nil || connack == nil || connack.ReasonCode != 0 {
			// Rejecting the connection outright is also correct.
			c.close()
			return
		}
		// An abrupt close publishes the Will. The broker must deny it because
		// the topic is outside this principal's local policy.
		_ = conn.Close()
		control.expectNoMessage(t, "whalerein/v1/presence/device/dev2", 500*time.Millisecond)
	})

	t.Run("late_policy_cannot_restore_revoked_authority", func(t *testing.T) {
		sendControl(t, control, "ping-fence", "ping", "revision 0\n")
		policy.set("device:dev1", devicePolicy(1))
		sendControl(t, control, "deny-fence", "deny", "device dev1\ngeneration 3\nhost host1\nkick 0\n")
		device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
		if err != nil {
			t.Fatalf("device connect: %v", err)
		}
		defer device.close()
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/event"); err == nil {
			t.Fatal("stale policy was installed after a newer fence")
		}
		// A newer revision is required to restore authority.
		policy.set("device:dev1", devicePolicy(4))
		device.close()
		device, _, err = dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
		if err != nil {
			t.Fatalf("device reconnect: %v", err)
		}
		if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/event"); err != nil {
			t.Fatalf("newer policy subscribe: %v", err)
		}
		fields := sendControl(t, control, "set-older", "set",
			"client whalerein-device-dev1\nkind device\ndevice dev1\nrevision 2\nttl 5000\n"+
				"acl subscribe 2 host1 whalerein/v1/h/host1/d/dev1/event\n")
		if fields["stale"] != "1" {
			t.Fatalf("older set was not fenced: %v", fields)
		}
	})

	t.Run("authorization_requests_only_on_connect", func(t *testing.T) {
		sendControl(t, control, "ping-auth", "ping", "revision 0\n")
		before := policy.count()
		host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect: %v", err)
		}
		defer host.close()
		for i := 0; i < 20; i++ {
			if err := host.publish(t, "whalerein/v1/h/host1/result", []byte("ok")); err != nil {
				t.Fatalf("publish %d: %v", i, err)
			}
		}
		if err := host.subscribe(t, "whalerein/v1/h/host1/request"); err != nil {
			t.Fatalf("subscribe: %v", err)
		}
		if delta := policy.count() - before; delta != 1 {
			t.Fatalf("expected one authentication request per connection, got %d", delta)
		}
	})

	t.Run("access_outage_denies_new_external_connections", func(t *testing.T) {
		sendControl(t, control, "ping-outage", "ping", "revision 0\n")
		policy.mu.Lock()
		policy.fail = true
		policy.mu.Unlock()
		if _, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token"); err == nil {
			t.Fatal("connection accepted while policy source unavailable")
		}
		policy.mu.Lock()
		policy.fail = false
		policy.mu.Unlock()
	})

	t.Run("broker_restart_clears_policy_and_presence", func(t *testing.T) {
		b.stop()
		policy.mu.Lock()
		policy.fail = true
		policy.mu.Unlock()
		restarted := startBroker(t, port, auth.URL+"/internal/broker/connect", 3*time.Second)
		if _, _, err := dial(t, restarted.address, "whalerein-host-host1", "host:host1", "host-token"); err == nil {
			t.Fatal("restarted broker accepted an external client without fresh policy")
		}
		policy.mu.Lock()
		policy.fail = false
		policy.mu.Unlock()
		restartedControl := controlClient(t, restarted)
		fields := sendControl(t, restartedControl, "snap-restart", "snapshot", "")
		if fields["clients"] != "" {
			t.Fatalf("restarted broker reported stale presence")
		}
		host, _, err := dial(t, restarted.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("host connect after restart: %v", err)
		}
		defer host.close()
		if err := host.publish(t, "whalerein/v1/h/host1/result", []byte("ok")); err != nil {
			t.Fatalf("publish after restart: %v", err)
		}
	})
}

// dialWithWill connects an external principal that registers a last will, which
// a clean DISCONNECT must not publish and an abrupt socket close must.
func dialWithWill(t *testing.T, address, id, username, password, willTopic string) (*client, *paho.Connack, error) {
	t.Helper()
	return dialWith(t, address, id, username, password, &paho.WillMessage{
		Topic: willTopic, Payload: []byte(`{"event":"device_offline","device_id":"dev1"}`), QoS: 1,
	})
}

// nextEventContaining consumes control events until one carries every marker.
func nextEventContaining(t *testing.T, control *client, markers ...string) []byte {
	t.Helper()
	deadline := time.After(5 * time.Second)
	for {
		select {
		case received := <-control.msgs:
			if received.Packet.Topic != "whalerein/v1/control/events" {
				continue
			}
			payload := received.Packet.Payload
			matched := true
			for _, marker := range markers {
				if !strings.Contains(string(payload), marker) {
					matched = false
					break
				}
			}
			if matched {
				return payload
			}
		case <-deadline:
			t.Fatalf("no control event containing %v", markers)
		}
	}
}

// TestNativeBrokerPresenceLifecycleAndRevocationScopes covers the broker-side
// edges the Go unit fixtures cannot reach: a real last will on a clean versus
// abrupt close, duplicate client-id takeover, one device connection holding
// grants for two Hosts, and the CONNACK reason that distinguishes stale policy
// from invalid credentials.
func TestNativeBrokerPresenceLifecycleAndRevocationScopes(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicyFor(1, "host1"))
	policy.set("host:host2", hostPolicyFor(1, "host2"))
	policy.set("device:dev1", devicePolicyFor(5, "host1"))

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 5*time.Second)
	control := controlClientID(t, b, "whalerein-access-lifecycle")
	sendControl(t, control, "ping-lifecycle", "ping", "revision 0\n")

	t.Run("clean_close_does_not_publish_a_will_but_abrupt_close_does", func(t *testing.T) {
		if err := control.subscribe(t, "whalerein/v1/presence/device/dev1"); err != nil {
			t.Fatalf("subscribe will: %v", err)
		}
		clean, _, err := dialWithWill(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token", "whalerein/v1/presence/device/dev1")
		if err != nil {
			t.Fatalf("clean connect: %v", err)
		}
		// A clean MQTT DISCONNECT must not be reported as an ungraceful edge.
		clean.close()
		control.expectNoMessage(t, "whalerein/v1/presence/device/dev1", 500*time.Millisecond)

		abrupt, _, err := dialWithWill(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token", "whalerein/v1/presence/device/dev1")
		if err != nil {
			t.Fatalf("abrupt connect: %v", err)
		}
		// Close the transport without DISCONNECT: the broker publishes the will.
		_ = abrupt.conn.Close()
		payload := control.next(t, "whalerein/v1/presence/device/dev1")
		if !strings.Contains(string(payload), "device_offline") {
			t.Fatalf("will payload = %q", payload)
		}
	})

	t.Run("duplicate_client_id_takeover_suppresses_the_superseded_disconnect", func(t *testing.T) {
		events := controlClientID(t, b, "whalerein-access-takeover")
		first, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("first connect: %v", err)
		}
		connected := nextEventContaining(t, events, "whalerein-host-host1", "event connected")
		_ = connected
		second, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
		if err != nil {
			t.Fatalf("takeover connect: %v", err)
		}
		nextEventContaining(t, events, "whalerein-host-host1", "event connected")
		// The superseded connection's close must not report the newer
		// connection offline; the plugin owns that branch.
		first.close()
		events.expectNoMessage(t, "whalerein/v1/control/events", 400*time.Millisecond)
		second.close()
		nextEventContaining(t, events, "whalerein-host-host1", "event disconnected")
	})

	t.Run("host_scoped_revocation_keeps_another_hosts_connection", func(t *testing.T) {
		policy.set("device:dev1", devicePolicyFor(5, "host1", "host2"))
		revoke := controlClientID(t, b, "whalerein-access-revoke")
		device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
		if err != nil {
			t.Fatalf("device connect: %v", err)
		}
		defer device.close()
		if err := device.subscribe(t, "whalerein/v1/h/host2/d/dev1/event"); err != nil {
			t.Fatalf("host2 subscribe: %v", err)
		}
		if err := device.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("before")); err != nil {
			t.Fatalf("host1 publish before revoke: %v", err)
		}
		fields := sendControl(t, revoke, "deny-host1", "deny",
			"device dev1\ngeneration 5\nhost host1\nkick 1\n")
		if fields["matched"] != "1" {
			t.Fatalf("host1 deny matched %q", fields["matched"])
		}
		// The connection still holds host2 authority, so it must stay open.
		select {
		case <-device.closed:
			t.Fatal("host-scoped revocation closed a connection with another Host's grant")
		case <-time.After(300 * time.Millisecond):
		}
		if err := device.publish(t, "whalerein/v1/h/host2/d/dev1/ready", []byte("after")); err != nil {
			t.Fatalf("host2 publish after revoking host1: %v", err)
		}
		if err := device.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("after")); err == nil {
			t.Fatal("revoked host1 topic still accepts publishes")
		}
		sendControl(t, revoke, "deny-host2", "deny",
			"device dev1\ngeneration 5\nhost host2\nkick 1\n")
		if !waitFor(t, 3*time.Second, func() bool {
			select {
			case <-device.closed:
				return true
			default:
				return false
			}
		}) {
			t.Fatal("last Host revocation did not close the connection")
		}
	})

	t.Run("stale_policy_connack_is_distinct_from_invalid_credentials", func(t *testing.T) {
		stalePort := freePort(t)
		stale := startBroker(t, stalePort, auth.URL+"/internal/broker/connect", time.Second)
		staleControl := controlClientID(t, stale, "whalerein-access-stale")
		sendControl(t, staleControl, "ping-stale", "ping", "revision 0\n")
		// Invalid credentials while policy is fresh: not authorized.
		_, connack, _ := dial(t, stale.address, "whalerein-host-unknown", "host:unknown", "token")
		if connack == nil || connack.ReasonCode != 0x87 {
			t.Fatalf("invalid credential connack = %+v", connack)
		}
		// Let the confirmed policy window lapse without a refresh. The stale
		// gate runs synchronously in the auth callback, so Mosquitto preserves
		// server-unavailable; the deferred completion path collapses every
		// failure to not-authorized and cannot carry a distinct reason.
		time.Sleep(1300 * time.Millisecond)
		_, connack, _ = dial(t, stale.address, "whalerein-host-host1", "host:host1", "host-token")
		if connack == nil || connack.ReasonCode != 0x88 {
			t.Fatalf("stale policy connack = %+v", connack)
		}
	})
}

func TestNativeBrokerManagedSessionExpiryRenewalAndScopedLogout(t *testing.T) {
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 10*time.Second)
	control := controlClient(t, b)
	snapshot := sendControl(t, control, "managed-capability", "snapshot", "")
	if snapshot["session_capability"] != "1" {
		t.Fatal("broker does not announce the managed session capability")
	}
	const readyTopic = "whalerein/v1/h/host1/d/dev1/ready"
	const eventTopic = "whalerein/v1/h/host1/d/dev1/event"
	setPolicy := func(session string, deadline time.Time) {
		policy.set("session:"+session, fmt.Sprintf(
			"whalerein/1\nok\nkind device\ndevice dev1\nrevision 1\nready 1\nsession %s 1 %d\n"+
				"acl write 1 host1 %s\nacl subscribe 1 host1 %s\nacl read 1 host1 %s\n",
			session, deadline.UnixMilli(), readyTopic, eventTopic, eventTopic))
	}
	open := func(session string) *client {
		t.Helper()
		conn, _, err := dial(t, b.address, "whalerein-session-"+session, "session:"+session, "fixture-token")
		if err != nil {
			t.Fatalf("open %s: %v", session, err)
		}
		t.Cleanup(conn.close)
		if err := conn.subscribe(t, eventTopic); err != nil {
			t.Fatalf("subscribe %s: %v", session, err)
		}
		return conn
	}
	start := time.Now()
	initial := start.Add(1200 * time.Millisecond)
	setPolicy("old-login", initial)
	setPolicy("new-login", start.Add(8*time.Second))
	old := open("old-login")
	current := open("new-login")
	renewed := start.Add(3500 * time.Millisecond)
	sendControl(t, control, "managed-renew", "renew_session", fmt.Sprintf(
		"session old-login\nsession_revision 2\ndeadline_ms %d\n", renewed.UnixMilli()))
	time.Sleep(time.Until(initial.Add(20 * time.Millisecond)))
	if err := old.publish(t, readyTopic, []byte("after renewal")); err != nil {
		t.Fatalf("renewed connection did not survive the first deadline: %v", err)
	}
	sendControl(t, control, "managed-revoke", "end_session", "session old-login\n")
	select {
	case <-old.closed:
	case <-time.After(2 * time.Second):
		t.Fatal("revocation did not close the live old session")
	}
	// A delayed auth response still claims this credential is valid.
	setPolicy("old-login", start.Add(8*time.Second))
	if conn, _, err := dial(t, b.address, "whalerein-session-old-login-late", "session:old-login", "fixture-token"); err == nil {
		conn.close()
		t.Fatal("deferred CONNECT reopened a fenced session")
	}
	if err := current.publish(t, readyTopic, []byte("sibling is live")); err != nil {
		t.Fatalf("old logout interrupted the new session of the same Device: %v", err)
	}
	setPolicy("partitioned", time.Now().Add(time.Second))
	idle := open("partitioned")
	select {
	case <-idle.closed:
	case <-time.After(3 * time.Second):
		t.Fatal("idle transport survived without renewal")
	}
	if err := current.publish(t, readyTopic, []byte("still live")); err != nil {
		t.Fatalf("unrelated expiry interrupted the new session: %v", err)
	}
}

// The global lease stays fresh while one managed connection is fenced, a
// Host reconnects, and the pending session installs a fresh policy on reconnect.
func TestNativeBrokerSeparatesGlobalAndManagedPolicyLeases(t *testing.T) {
	policy := newAuthPolicy()
	policy.set("host:host1", hostPolicy(1))
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	b := startBrokerWithoutPolicy(t, freePort(t), auth.URL+"/internal/broker/connect", 2*time.Second)
	if _, ack, _ := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token"); ack == nil || ack.ReasonCode < 0x80 || policy.count() != 0 {
		t.Fatalf("external Host admitted before global policy confirmation: %+v", ack)
	}
	control := controlClient(t, b)
	sendControl(t, control, "fresh", "ping", "")
	capability := sendControl(t, control, "capability", "snapshot", "")
	if capability["managed_policy_lease"] != "1" {
		t.Fatal("broker must advertise independent managed policy leases")
	}

	const topic = "whalerein/v1/h/host1/request"
	deadline := time.Now().Add(time.Minute).UnixMilli()
	open := func(session string) (*client, string) {
		t.Helper()
		policy.set("session:"+session, fmt.Sprintf(
			"whalerein/1\nok\nkind device\ndevice dev1\nrevision 1\nready 1\nsession %s 1 %d\nacl write 1 host1 %s\n",
			session, deadline, topic))
		id := "whalerein-session-" + session
		conn, _, err := dial(t, b.address, id, "session:"+session, "fixture-token")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(conn.close)
		return conn, nextConnectionRef(t, control, id)
	}
	renew := func(session, ref string, revision int) map[string]string {
		t.Helper()
		return sendControl(t, control, "renew-"+session, "set", fmt.Sprintf(
			"client whalerein-session-%s\nref %s\nkind device\ndevice dev1\nrevision %d\nttl 6000\nsession %s\nsession_revision 1\npolicy_sequence 0\ndeadline_ms %d\nacl write %d host1 %s\n",
			session, ref, revision, session, deadline, revision, topic))
	}

	pending, oldRef := open("pending")
	healthy, healthyRef := open("healthy")
	renew("healthy", healthyRef, 1)
	receiver, _, err := dialWithSettings(t, b.address, "whalerein-host-host1", "host:host1", "host-token", nil, true)
	if err != nil {
		t.Fatal(err)
	}
	defer receiver.close()
	if err := receiver.subscribe(t, topic); err != nil {
		t.Fatal(err)
	}
	next := func() *paho.Publish {
		t.Helper()
		select {
		case message := <-receiver.msgs:
			return message.Packet
		case <-time.After(time.Second):
			t.Fatal("Host did not receive the next authorized message")
			return nil
		}
	}
	if err := pending.publish(t, topic, []byte("hold")); err != nil {
		t.Fatal(err)
	}
	first := next()
	if string(first.Payload) != "hold" {
		t.Fatal("unexpected initial message")
	}
	// The Host still owes the only permitted PUBACK, so this publish queues.
	if err := pending.publish(t, topic, []byte("queued before suspension")); err != nil {
		t.Fatal(err)
	}
	sendControl(t, control, "pause-pending", "remove",
		"client whalerein-session-pending\nref "+oldRef+"\nkick 1\n")
	select {
	case <-pending.closed:
	case <-time.After(time.Second):
		t.Fatal("pending managed connection was not closed")
	}
	sendControl(t, control, "still-fresh", "ping", "")
	// Queue a healthy message behind the one we just fenced, then release
	// the Host's only in-flight slot. The broker must drop the denied head
	// and advance to the healthy message without another publish.
	if err := healthy.publish(t, topic, []byte("healthy")); err != nil {
		t.Fatal(err)
	}
	if err := receiver.paho.Ack(first); err != nil {
		t.Fatal(err)
	}
	if string(next().Payload) != "healthy" {
		t.Fatal("the suspended publisher's queued message reached the Host")
	}
	receiver.close()
	host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("pending session prevented Host reconnect: %v", err)
	}
	t.Cleanup(host.close)
	if err := healthy.publish(t, topic, []byte("fixture")); err != nil {
		t.Fatalf("sibling connection was interrupted: %v", err)
	}

	policy.set("session:pending", "whalerein/1\ndeny unavailable\n")
	if _, ack, _ := dial(t, b.address, "whalerein-session-pending", "session:pending", "fixture-token"); ack == nil || ack.ReasonCode != 0x88 {
		t.Fatalf("pending authority must ask the client to retry: %+v", ack)
	}
	policy.set("session:pending", "whalerein/1\ndeny unauthorized\n")
	if _, ack, _ := dial(t, b.address, "whalerein-session-pending", "session:pending", "fixture-token"); ack == nil || ack.ReasonCode != 0x87 {
		t.Fatalf("invalid session must still be rejected as unauthorized: %+v", ack)
	}
	replacement, replacementRef := open("pending")
	if replacementRef == oldRef {
		t.Fatal("reconnect reused the suspended connection reference")
	}
	if fields := renew("pending", oldRef, 2); fields["absent"] != "1" {
		t.Fatal("late policy application did not fence its old connection")
	}
	if fields := sendControl(t, control, "late-pause", "remove",
		"client whalerein-session-pending\nref "+oldRef+"\nkick 1\n"); fields["absent"] != "1" {
		t.Fatal("late suspension was applied to a replacement")
	}
	renew("pending", replacementRef, 1)
	if err := replacement.publish(t, topic, []byte("fixture")); err != nil {
		t.Fatalf("fresh authenticated replacement did not recover: %v", err)
	}

	expiring, _ := open("expiring")
	ticker := time.NewTicker(300 * time.Millisecond)
	defer ticker.Stop()
	timeout := time.After(4 * time.Second)
	for {
		select {
		case <-expiring.closed:
			if err := healthy.publish(t, topic, []byte("fixture")); err != nil {
				t.Fatalf("healthy explicitly renewed lease did not survive: %v", err)
			}
			return
		case <-ticker.C:
			sendControl(t, control, "keep-line-fresh", "ping", "")
		case <-timeout:
			t.Fatal("global pings renewed the unverified session policy lease")
		}
	}
}

func (c *client) publishWith(t *testing.T, topic string, qos byte, properties *paho.PublishProperties, payload []byte) error {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	response, err := c.paho.Publish(ctx, &paho.Publish{
		Topic: topic, QoS: qos, Properties: properties, Payload: payload,
	})
	if err != nil {
		return err
	}
	if response != nil && response.ReasonCode >= 0x80 {
		return fmt.Errorf("publish rejected with reason %d", response.ReasonCode)
	}
	return nil
}

func expiry(seconds uint32) *paho.PublishProperties {
	return &paho.PublishProperties{MessageExpiry: &seconds}
}

// nextConnectionRef reads the ordered lifecycle event for one client and
// returns the Broker-issued connection reference.
func nextConnectionRef(t *testing.T, control *client, clientID string) string {
	t.Helper()
	event := nextEventContaining(t, control, "event connected", clientID)
	for _, line := range strings.Split(string(event), "\n") {
		if strings.HasPrefix(line, "ref ") {
			return strings.TrimPrefix(line, "ref ")
		}
	}
	t.Fatalf("connect event carries no connection ref: %s", event)
	return ""
}

func TestNativeBrokerConnectionIdentityAndDeliveryFencing(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", `whalerein/1
ok
kind host
host host1
revision 3
ready 1
acl subscribe 3 - whalerein/v1/h/host1/query
acl read 3 - whalerein/v1/h/host1/query
acl write 3 - whalerein/v1/h/host1/query-result
`)
	policy.set("device:dev1", `whalerein/1
ok
kind device
device dev1
revision 3
ready 1
acl write 3 host1 whalerein/v1/h/host1/d/dev1/query
acl subscribe 3 host1 whalerein/v1/h/host1/d/dev1/reply
acl read 3 host1 whalerein/v1/h/host1/d/dev1/reply
`)

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 30*time.Second)
	control := controlClient(t, b)
	if err := control.subscribe(t, "whalerein/v1/h/host1/query-result"); err != nil {
		t.Fatalf("access subscribe query-result: %v", err)
	}

	host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("host connect: %v", err)
	}
	defer host.close()

	t.Run("ingress_is_stamped_with_the_broker_connection_reference", func(t *testing.T) {
		time.Sleep(100 * time.Millisecond)
		if err := host.publishWith(t, "whalerein/v1/h/host1/query-result", 1, expiry(30), []byte("result")); err != nil {
			t.Fatalf("host query-result publish: %v", err)
		}
		wantRef := nextConnectionRef(t, control, "whalerein-host-host1")
		deadline := time.After(5 * time.Second)
		for {
			select {
			case received := <-control.msgs:
				if received.Packet.Topic != "whalerein/v1/h/host1/query-result" {
					continue
				}
				got := received.Packet.Properties.User.Get("whalerein-connection")
				if got != wantRef {
					t.Fatalf("ingress stamp %q, want %q", got, wantRef)
				}
				return
			case <-deadline:
				t.Fatal("no stamped query-result delivered")
			}
		}
	})

	t.Run("client_supplied_connection_stamp_is_rejected", func(t *testing.T) {
		properties := expiry(30)
		properties.User.Add("whalerein-connection", "forged:1")
		if err := host.publishWith(t, "whalerein/v1/h/host1/query-result", 1, properties, []byte("forged")); err == nil {
			t.Fatal("forged connection stamp accepted")
		}
	})

	device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
	if err != nil {
		t.Fatalf("device connect: %v", err)
	}
	defer device.close()
	if err := device.subscribe(t, "whalerein/v1/h/host1/d/dev1/reply"); err != nil {
		t.Fatalf("device subscribe reply: %v", err)
	}
	time.Sleep(100 * time.Millisecond)
	deviceRef := nextConnectionRef(t, control, "whalerein-device-dev1")

	t.Run("reply_requires_the_exact_live_connection_target", func(t *testing.T) {
		properties := expiry(30)
		if err := control.publishWith(t, "whalerein/v1/h/host1/d/dev1/reply", 1, properties, []byte("untargeted")); err != nil {
			t.Fatalf("untargeted reply publish: %v", err)
		}
		device.expectNoMessage(t, "whalerein/v1/h/host1/d/dev1/reply", 300*time.Millisecond)

		properties = expiry(30)
		properties.User.Add("whalerein-target", "stale:1")
		if err := control.publishWith(t, "whalerein/v1/h/host1/d/dev1/reply", 1, properties, []byte("stale")); err != nil {
			t.Fatalf("stale targeted reply publish: %v", err)
		}
		device.expectNoMessage(t, "whalerein/v1/h/host1/d/dev1/reply", 300*time.Millisecond)

		properties = expiry(30)
		properties.User.Add("whalerein-target", deviceRef)
		if err := control.publishWith(t, "whalerein/v1/h/host1/d/dev1/reply", 1, properties, []byte("targeted")); err != nil {
			t.Fatalf("targeted reply publish: %v", err)
		}
		if got := string(device.next(t, "whalerein/v1/h/host1/d/dev1/reply")); got != "targeted" {
			t.Fatalf("delivered %q", got)
		}
	})

}

func TestNativeBrokerEpochChangesAcrossRestart(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 10*time.Second)
	control := controlClient(t, b)
	first := sendControl(t, control, "snap-epoch-1", "snapshot", "")["epoch"]
	if first == "" {
		t.Fatal("first broker epoch is empty")
	}
	b.stop()
	restarted := startBroker(t, port, auth.URL+"/internal/broker/connect", 10*time.Second)
	second := sendControl(t, controlClient(t, restarted), "snap-epoch-2", "snapshot", "")["epoch"]
	if second == "" || second == first {
		t.Fatalf("broker epoch did not change across restart: %q then %q", first, second)
	}
}

// nextConnectionIdentity returns the Broker reference and numeric connection
// id from the ordered lifecycle event for one accepted connection.
func nextConnectionIdentity(t *testing.T, control *client, clientID string) (string, string) {
	t.Helper()
	event := nextEventContaining(t, control, "event connected", clientID)
	ref := ""
	conn := ""
	for _, line := range strings.Split(string(event), "\n") {
		switch {
		case strings.HasPrefix(line, "ref "):
			ref = strings.TrimPrefix(line, "ref ")
		case strings.HasPrefix(line, "conn "):
			conn = strings.TrimPrefix(line, "conn ")
		}
	}
	if ref == "" || conn == "" {
		t.Fatalf("connect event lacks connection identity: %s", event)
	}
	return ref, conn
}

func TestNativeBrokerSameIDReplacementIsolation(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("device:dev1", `whalerein/1
ok
kind device
device dev1
revision 6
ready 1
acl write 6 host1 whalerein/v1/h/host1/d/dev1/query
acl subscribe 6 host1 whalerein/v1/h/host1/d/dev1/reply
acl read 6 host1 whalerein/v1/h/host1/d/dev1/reply
acl write 6 host1 whalerein/v1/h/host1/d/dev1/ready
`)

	port := freePort(t)
	b := startBroker(t, port, auth.URL+"/internal/broker/connect", 30*time.Second)
	control := controlClient(t, b)

	first, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
	if err != nil {
		t.Fatalf("first connect: %v", err)
	}
	if err := first.subscribe(t, "whalerein/v1/h/host1/d/dev1/reply"); err != nil {
		t.Fatalf("first subscribe: %v", err)
	}
	firstRef, firstConn := nextConnectionIdentity(t, control, "whalerein-device-dev1")

	// A replacement after a fresh grant carries a higher generation.
	policy.set("device:dev1", `whalerein/1
ok
kind device
device dev1
revision 7
ready 1
acl write 7 host1 whalerein/v1/h/host1/d/dev1/query
acl subscribe 7 host1 whalerein/v1/h/host1/d/dev1/reply
acl read 7 host1 whalerein/v1/h/host1/d/dev1/reply
acl write 7 host1 whalerein/v1/h/host1/d/dev1/ready
`)
	second, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
	if err != nil {
		t.Fatalf("replacement connect: %v", err)
	}
	defer second.close()
	if err := second.subscribe(t, "whalerein/v1/h/host1/d/dev1/reply"); err != nil {
		t.Fatalf("replacement subscribe: %v", err)
	}
	secondRef, _ := nextConnectionIdentity(t, control, "whalerein-device-dev1")
	if firstRef == secondRef {
		t.Fatalf("replacement reused connection reference %q", firstRef)
	}

	t.Run("stale_target_cannot_deliver_to_the_replacement", func(t *testing.T) {
		properties := expiry(30)
		properties.User.Add("whalerein-target", firstRef)
		if err := control.publishWith(t, "whalerein/v1/h/host1/d/dev1/reply", 1, properties, []byte("stale")); err != nil {
			t.Fatalf("publish stale target: %v", err)
		}
		second.expectNoMessage(t, "whalerein/v1/h/host1/d/dev1/reply", 300*time.Millisecond)

		properties = expiry(30)
		properties.User.Add("whalerein-target", secondRef)
		if err := control.publishWith(t, "whalerein/v1/h/host1/d/dev1/reply", 1, properties, []byte("current")); err != nil {
			t.Fatalf("publish current target: %v", err)
		}
		if got := string(second.next(t, "whalerein/v1/h/host1/d/dev1/reply")); got != "current" {
			t.Fatalf("delivered %q", got)
		}
	})

	t.Run("stale_kick_cannot_close_the_replacement", func(t *testing.T) {
		fields := sendControl(t, control, "kick-stale", "kick",
			"client whalerein-device-dev1\nconn "+firstConn+"\n")
		if fields["absent"] != "1" {
			t.Fatalf("stale kick was not reported absent: %v", fields)
		}
		if err := second.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("alive")); err != nil {
			t.Fatalf("replacement was closed by a stale kick: %v", err)
		}
	})

	t.Run("stale_deny_scope_cannot_revoke_the_replacement", func(t *testing.T) {
		fields := sendControl(t, control, "deny-stale", "deny",
			"device dev1\ngeneration 6\nhost host1\nconn "+firstConn+"\nkick 1\n")
		if fields["matched"] != "0" {
			t.Fatalf("stale connection-scoped deny matched %q", fields["matched"])
		}
		if err := second.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("still-authorized")); err != nil {
			t.Fatalf("replacement lost authority from a stale deny: %v", err)
		}
	})

	t.Run("revocation_fences_final_delivery_without_kicking", func(t *testing.T) {
		fields := sendControl(t, control, "deny-current", "deny",
			"device dev1\ngeneration 7\nhost host1\nkick 0\n")
		if fields["matched"] != "1" {
			t.Fatalf("current deny matched %q", fields["matched"])
		}
		properties := expiry(30)
		properties.User.Add("whalerein-target", secondRef)
		if err := control.publishWith(t, "whalerein/v1/h/host1/d/dev1/reply", 1, properties, []byte("after-revoke")); err != nil {
			t.Fatalf("publish after revoke: %v", err)
		}
		second.expectNoMessage(t, "whalerein/v1/h/host1/d/dev1/reply", 300*time.Millisecond)
		if err := second.publish(t, "whalerein/v1/h/host1/d/dev1/ready", []byte("after-revoke")); err == nil {
			t.Fatal("revoked connection still publishes")
		}
	})
}

// usageLine is one metered connection in a `event usage` broker message.
type usageLine struct {
	kind   string
	host   string
	device string
	conn   uint64
	ref    string
	in     uint64
	out    uint64
	seq    uint64
}

type usageEvent struct {
	raw   []byte
	epoch string
	flush uint64
	count int
	lines []usageLine
}

func parseUsageEvent(t *testing.T, payload []byte) usageEvent {
	t.Helper()
	event := usageEvent{raw: payload}
	lines := strings.Split(strings.TrimSuffix(string(payload), "\n"), "\n")
	if len(lines) < 4 || lines[0] != "whalerein/1" {
		t.Fatalf("malformed usage event: %q", payload)
	}
	for _, line := range lines[1:] {
		key, value, ok := strings.Cut(line, " ")
		if !ok {
			t.Fatalf("malformed usage field %q", line)
		}
		switch key {
		case "event":
			if value != "usage" {
				t.Fatalf("usage event type %q", value)
			}
		case "epoch":
			event.epoch = value
		case "flush":
			var err error
			event.flush, err = strconv.ParseUint(value, 10, 64)
			if err != nil || event.flush == 0 {
				t.Fatalf("usage flush %q: %v", value, err)
			}
		case "count":
			var err error
			event.count, err = strconv.Atoi(value)
			if err != nil {
				t.Fatalf("usage count %q: %v", value, err)
			}
		case "meter":
			fields := strings.Split(value, " ")
			if len(fields) != 8 {
				t.Fatalf("meter line has %d fields: %q", len(fields), line)
			}
			var metered usageLine
			metered.kind = fields[0]
			metered.host = fields[1]
			metered.device = fields[2]
			var err error
			if metered.conn, err = strconv.ParseUint(fields[3], 10, 64); err != nil {
				t.Fatalf("meter conn %q: %v", fields[3], err)
			}
			metered.ref = fields[4]
			if metered.in, err = strconv.ParseUint(fields[5], 10, 64); err != nil {
				t.Fatalf("meter in %q: %v", fields[5], err)
			}
			if metered.out, err = strconv.ParseUint(fields[6], 10, 64); err != nil {
				t.Fatalf("meter out %q: %v", fields[6], err)
			}
			if metered.seq, err = strconv.ParseUint(fields[7], 10, 64); err != nil || metered.seq == 0 {
				t.Fatalf("meter sequence %q: %v", fields[7], err)
			}
			if metered.kind != "host" && metered.kind != "device" {
				t.Fatalf("meter kind %q", metered.kind)
			}
			event.lines = append(event.lines, metered)
		default:
			t.Fatalf("unexpected usage field %q", line)
		}
	}
	if event.epoch == "" || event.flush == 0 {
		t.Fatalf("usage event lacks epoch or flush: %q", payload)
	}
	if event.count != len(event.lines) {
		t.Fatalf("usage count %d != %d meter lines", event.count, len(event.lines))
	}
	for _, line := range event.lines {
		epoch, conn, ok := strings.Cut(line.ref, ":")
		if !ok || epoch != event.epoch || conn != strconv.FormatUint(line.conn, 10) {
			t.Fatalf("meter ref %q does not match epoch %q and conn %d", line.ref, event.epoch, line.conn)
		}
	}
	return event
}

// nextUsageEvent consumes control events until one is a usage flush.
func nextUsageEvent(t *testing.T, control *client) usageEvent {
	t.Helper()
	deadline := time.After(5 * time.Second)
	for {
		select {
		case received := <-control.msgs:
			if received.Packet.Topic != "whalerein/v1/control/events" {
				continue
			}
			if !strings.Contains(string(received.Packet.Payload), "\nevent usage\n") {
				continue
			}
			return parseUsageEvent(t, received.Packet.Payload)
		case <-deadline:
			t.Fatal("no usage event")
		}
	}
}

// nextUsageLine consumes usage events until one lists the given connection
// reference.
func nextUsageLine(t *testing.T, control *client, ref string) (usageEvent, usageLine) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) {
		event := nextUsageEvent(t, control)
		for _, line := range event.lines {
			if line.ref == ref {
				return event, line
			}
		}
	}
	t.Fatalf("no usage line for %q", ref)
	return usageEvent{}, usageLine{}
}

func TestNativeBrokerUsageCounterFlush(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 30*time.Second)
	control := controlClient(t, b)
	epoch := sendControl(t, control, "usage-snapshot", "snapshot", "")["epoch"]
	if epoch == "" {
		t.Fatal("snapshot has no broker epoch")
	}

	host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("host connect: %v", err)
	}
	defer host.close()
	hostRef, hostConn := nextConnectionIdentity(t, control, "whalerein-host-host1")

	const resultTopic = "whalerein/v1/h/host1/result"
	payload := []byte("hello")
	if err := host.publish(t, resultTopic, payload); err != nil {
		t.Fatalf("host publish: %v", err)
	}
	event, line := nextUsageLine(t, control, hostRef)
	if event.epoch != epoch {
		t.Fatalf("usage epoch %q, want %q", event.epoch, epoch)
	}
	if line.kind != "host" || line.host != "host1" || line.device != "-" {
		t.Fatalf("host usage identity: %+v", line)
	}
	if line.conn != mustUint(t, hostConn) || line.ref != epoch+":"+hostConn {
		t.Fatalf("usage ref %q conn %d, want %s:%s", line.ref, line.conn, epoch, hostConn)
	}
	if want := uint64(len(resultTopic) + len(payload)); line.in != want || line.out != 0 {
		t.Fatalf("host usage in/out = %d/%d, want %d/0", line.in, line.out, want)
	}
	if line.seq != 1 {
		t.Fatalf("first host flush sequence = %d", line.seq)
	}

	// Cumulative counters only grow, and each flush advances the sequence.
	if err := host.publish(t, resultTopic, []byte("more")); err != nil {
		t.Fatalf("second host publish: %v", err)
	}
	_, second := nextUsageLine(t, control, hostRef)
	if second.out != 0 || second.in <= line.in {
		t.Fatalf("host cumulative counters %d -> %d (out %d)", line.in, second.in, second.out)
	}
	if second.seq != line.seq+1 {
		t.Fatalf("host flush sequence %d -> %d", line.seq, second.seq)
	}

	device, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
	if err != nil {
		t.Fatalf("device connect: %v", err)
	}
	defer device.close()
	const eventTopic = "whalerein/v1/h/host1/d/dev1/event"
	if err := device.subscribe(t, eventTopic); err != nil {
		t.Fatalf("device subscribe: %v", err)
	}
	deviceRef, deviceConn := nextConnectionIdentity(t, control, "whalerein-device-dev1")

	delivered := []byte("payload")
	if err := control.publish(t, eventTopic, delivered); err != nil {
		t.Fatalf("event publish: %v", err)
	}
	if got := string(device.next(t, eventTopic)); got != string(delivered) {
		t.Fatalf("delivered %q", got)
	}
	_, deviceLine := nextUsageLine(t, control, deviceRef)
	if deviceLine.kind != "device" || deviceLine.host != "-" || deviceLine.device != "dev1" {
		t.Fatalf("device usage identity: %+v", deviceLine)
	}
	if deviceLine.conn != mustUint(t, deviceConn) {
		t.Fatalf("device usage conn %d, want %s", deviceLine.conn, deviceConn)
	}
	// Ingress from the Access control identity is not attributed to a Host or
	// Device, so only delivery appears on the device connection.
	if want := uint64(len(eventTopic) + len(delivered)); deviceLine.out != want || deviceLine.in != 0 {
		t.Fatalf("device usage in/out = %d/%d, want 0/%d", deviceLine.in, deviceLine.out, want)
	}
}

func mustUint(t *testing.T, value string) uint64 {
	t.Helper()
	parsed, err := strconv.ParseUint(value, 10, 64)
	if err != nil {
		t.Fatalf("parse %q: %v", value, err)
	}
	return parsed
}

func TestNativeBrokerUsageFlushIsBounded(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("device:dev1", devicePolicy(1))

	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 60*time.Second)
	control := controlClient(t, b)
	const readyTopic = "whalerein/v1/h/host1/d/dev1/ready"

	// The plugin emits at most 128 connections per usage event. More dirty
	// connections than that must arrive in several bounded events.
	const connections = 130
	clients := make([]*client, 0, connections)
	for index := 0; index < connections; index++ {
		opened, _, err := dial(t, b.address,
			fmt.Sprintf("whalerein-device-bounded-%03d", index), "device:dev1", "device-token")
		if err != nil {
			t.Fatalf("connect %d: %v", index, err)
		}
		clients = append(clients, opened)
		t.Cleanup(opened.close)
	}
	// Synchronize on a flush boundary with one connection, then publish from
	// every connection inside one flush interval.
	if err := clients[0].publish(t, readyTopic, []byte("x")); err != nil {
		t.Fatalf("sentinel publish: %v", err)
	}
	sentinel := nextUsageEvent(t, control)
	if len(sentinel.lines) != 1 {
		t.Fatalf("sentinel flush lists %d connections, want only the changed one", len(sentinel.lines))
	}

	var wait sync.WaitGroup
	errs := make(chan error, connections)
	for _, opened := range clients {
		wait.Add(1)
		go func(c *client) {
			defer wait.Done()
			if err := c.publish(t, readyTopic, []byte("y")); err != nil {
				errs <- err
			}
		}(opened)
	}
	wait.Wait()
	close(errs)
	for err := range errs {
		t.Fatalf("burst publish: %v", err)
	}

	seen := map[string]bool{}
	events := 0
	deadline := time.After(15 * time.Second)
	for len(seen) < connections {
		var event usageEvent
		select {
		case received := <-control.msgs:
			if received.Packet.Topic != "whalerein/v1/control/events" ||
				!strings.Contains(string(received.Packet.Payload), "\nevent usage\n") {
				continue
			}
			event = parseUsageEvent(t, received.Packet.Payload)
		case <-deadline:
			t.Fatalf("only %d of %d connections flushed", len(seen), connections)
		}
		events++
		if len(event.lines) > 128 {
			t.Fatalf("usage event carries %d lines, want at most 128", len(event.lines))
		}
		if len(event.raw) > 16384 {
			t.Fatalf("usage event is %d bytes, want at most 16384", len(event.raw))
		}
		for _, line := range event.lines {
			seen[line.ref] = true
		}
		if events == 1 && len(event.lines) != 128 {
			t.Fatalf("first burst flush carries %d lines, want the 128-line bound", len(event.lines))
		}
	}
	if events < 2 {
		t.Fatalf("%d connections flushed in %d event, want a bounded split", connections, events)
	}
}

func TestNativeBrokerBlockedPrincipals(t *testing.T) {
	if _, err := exec.LookPath("cc"); err != nil {
		t.Skip("C compiler not available")
	}
	policy := newAuthPolicy()
	auth := httptest.NewServer(policy)
	t.Cleanup(auth.Close)
	policy.set("host:host1", hostPolicy(1))
	policy.set("device:dev1", devicePolicy(1))

	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 30*time.Second)
	control := controlClient(t, b)
	sendControl(t, control, "block-ping", "ping", "revision 0\n")

	before := policy.count()
	until := time.Now().Add(700 * time.Millisecond).UnixMilli()
	fields := sendControl(t, control, "block-set", "block set",
		fmt.Sprintf("principal device dev1 %d 5\n", until))
	if fields["applied"] != "1" || fields["entries"] != "1" || fields["revision"] != "5" {
		t.Fatalf("block set reply: %v", fields)
	}
	// A blocked principal is refused synchronously with CONNACK 0x89 and never
	// reaches the Access authentication endpoint.
	_, connack, _ := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token")
	if connack == nil || connack.ReasonCode != 0x89 {
		t.Fatalf("blocked device connack = %+v", connack)
	}
	if delta := policy.count() - before; delta != 0 {
		t.Fatalf("blocked CONNECT made %d Access authentication request(s)", delta)
	}
	// Another principal is unaffected.
	host, _, err := dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("host connect while device is blocked: %v", err)
	}
	host.close()

	// A stale revision cannot extend the block past its switch deadline.
	later := time.Now().Add(time.Hour).UnixMilli()
	fields = sendControl(t, control, "block-stale", "block set",
		fmt.Sprintf("principal device dev1 %d 4\n", later))
	if fields["applied"] != "0" {
		t.Fatalf("stale block set applied: %v", fields)
	}
	time.Sleep(time.Until(time.UnixMilli(until)) + 300*time.Millisecond)
	if _, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token"); err != nil {
		t.Fatalf("expired block still denies CONNECT: %v", err)
	}
	fields = sendControl(t, control, "block-purge", "block clear", "")
	if fields["entries"] != "0" || fields["applied"] != "0" {
		t.Fatalf("expired block was not purged: %v", fields)
	}

	// A stale clear cannot revoke a newer block; a matching revision can.
	fields = sendControl(t, control, "block-newer", "block set",
		fmt.Sprintf("principal device dev1 %d 6\n", later))
	if fields["applied"] != "1" {
		t.Fatalf("newer block set: %v", fields)
	}
	fields = sendControl(t, control, "block-clear-stale", "block clear",
		"principal device dev1 0 5\n")
	if fields["applied"] != "0" || fields["entries"] != "1" {
		t.Fatalf("stale clear removed a newer block: %v", fields)
	}
	if _, connack, _ = dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token"); connack == nil || connack.ReasonCode != 0x89 {
		t.Fatalf("newer block connack = %+v", connack)
	}
	fields = sendControl(t, control, "block-clear-current", "block clear",
		"principal device dev1 0 6\n")
	if fields["applied"] != "1" || fields["entries"] != "0" {
		t.Fatalf("current clear reply: %v", fields)
	}
	if _, _, err := dial(t, b.address, "whalerein-device-dev1", "device:dev1", "device-token"); err != nil {
		t.Fatalf("cleared device still denied: %v", err)
	}

	// `block clear` without entries drops the whole set.
	fields = sendControl(t, control, "block-host", "block set",
		fmt.Sprintf("principal host host1 %d 7\n", later))
	if fields["entries"] != "1" {
		t.Fatalf("host block set: %v", fields)
	}
	if _, connack, _ = dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token"); connack == nil || connack.ReasonCode != 0x89 {
		t.Fatalf("blocked host connack = %+v", connack)
	}

	// A managed session has no Device id in its username. Access pushes the
	// session principal itself so the synchronous gate can deny it before
	// deferred auth would answer 0x87.
	sessionBody := strings.Replace(devicePolicy(1), "revision 1\n",
		fmt.Sprintf("session sess1 1 %d\nrevision 1\n", time.Now().Add(time.Hour).UnixMilli()), 1)
	policy.set("session:sess1", sessionBody)
	session, _, err := dial(t, b.address, "whalerein-session-sess1", "session:sess1", "session-token")
	if err != nil {
		t.Fatalf("unblocked session connect: %v", err)
	}
	session.close()
	fields = sendControl(t, control, "block-session", "block set",
		fmt.Sprintf("principal session sess1 %d 8\n", later))
	if fields["applied"] != "1" || fields["entries"] != "2" {
		t.Fatalf("session block set: %v", fields)
	}
	if _, connack, _ = dial(t, b.address, "whalerein-session-sess1", "session:sess1", "session-token"); connack == nil || connack.ReasonCode != 0x89 {
		t.Fatalf("blocked session connack = %+v", connack)
	}

	fields = sendControl(t, control, "block-clear-all", "block clear", "")
	if fields["applied"] != "2" || fields["entries"] != "0" {
		t.Fatalf("clear all reply: %v", fields)
	}
	host, _, err = dial(t, b.address, "whalerein-host-host1", "host:host1", "host-token")
	if err != nil {
		t.Fatalf("host connect after clear: %v", err)
	}
	host.close()
	if _, _, err := dial(t, b.address, "whalerein-session-sess1", "session:sess1", "session-token"); err != nil {
		t.Fatalf("session connect after clear: %v", err)
	}
}

func TestNativeBrokerRejectsDeferredConnectFromBeforeSuspension(t *testing.T) {
	policy := newAuthPolicy()
	captured := make(chan struct{})
	release := make(chan struct{})
	auth := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if err := r.ParseForm(); err != nil {
			http.Error(w, "invalid form", 400)
			return
		}
		if r.Form.Get("clientid") == "whalerein-session-pending-replacement" {
			policy.mu.Lock()
			oldBody := policy.bodies[r.Form.Get("username")]
			policy.mu.Unlock()
			close(captured)
			<-release
			fmt.Fprint(w, oldBody)
			return
		}
		policy.ServeHTTP(w, r)
	}))
	defer auth.Close()
	defer close(release)
	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 5*time.Second)
	control := controlClient(t, b)
	topic := "whalerein/v1/h/host1/request"
	policy.set("session:pending", fmt.Sprintf("whalerein/1\nok\nkind device\ndevice dev1\nrevision 1\nready 1\nsession pending 1 %d\nacl write 1 host1 %s\n", time.Now().Add(time.Minute).UnixMilli(), topic))
	old, _, err := dial(t, b.address, "whalerein-session-pending", "session:pending", "fixture-token")
	if err != nil {
		t.Fatal(err)
	}
	defer old.close()
	ref := nextConnectionRef(t, control, "whalerein-session-pending")
	type result struct {
		c   *client
		ack *paho.Connack
		err error
	}
	resultCh := make(chan result, 1)
	go func() {
		replacement, ack, connectErr := dial(t, b.address, "whalerein-session-pending-replacement", "session:pending", "fixture-token")
		resultCh <- result{replacement, ack, connectErr}
	}()
	select {
	case <-captured:
	case <-time.After(time.Second):
		t.Fatal("did not capture old authorization")
	}
	policy.set("session:pending", "whalerein/1\ndeny unavailable\n")
	sendControl(t, control, "pause", "remove", "client whalerein-session-pending\nref "+ref+"\nkick 1\n")
	go func() { release <- struct{}{} }()
	r := <-resultCh
	if r.err == nil {
		r.c.close()
		t.Fatal("deferred authorization from before suspension was accepted")
	}
	if r.ack == nil || r.ack.ReasonCode != 0x88 {
		t.Fatalf("suspension returned an unexpected CONNACK: %v", r.ack)
	}
	policy.set("session:pending", fmt.Sprintf("whalerein/1\nok\nkind device\ndevice dev1\nrevision 1\nready 1\nsession pending 1 %d\nacl write 1 host1 %s\n", time.Now().Add(time.Minute).UnixMilli(), topic))
	fresh, _, err := dial(t, b.address, "whalerein-session-pending-fresh", "session:pending", "fixture-token")
	if err != nil {
		t.Fatalf("fresh authorized reconnect failed: %v", err)
	}
	fresh.close()
}

func TestNativeBrokerRenewsRemainingHostAfterScopedRevocation(t *testing.T) {
	fixture := newAuthPolicy()
	auth := httptest.NewServer(fixture)
	defer auth.Close()
	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 5*time.Second)
	access := controlClient(t, b)
	expiry := time.Now().Add(time.Minute).UnixMilli()
	fixture.set("session:fixture", fmt.Sprintf("whalerein/1\nok\nkind device\ndevice dev1\nrevision 8\nready 1\nsession fixture 2 %d\nacl write 8 host1 whalerein/v1/h/host1/request\nacl write 3 host2 whalerein/v1/h/host2/request\n", expiry))
	c, _, err := dial(t, b.address, "whalerein-session-fixture", "session:fixture", "fixture-token")
	if err != nil {
		t.Fatal(err)
	}
	defer c.close()
	ref := nextConnectionRef(t, access, "whalerein-session-fixture")
	sendControl(t, access, "deny-host1", "deny", "device dev1\ngeneration 8\nhost host1\nkick 1\n")
	if err := c.publish(t, "whalerein/v1/h/host2/request", []byte("fixture")); err != nil {
		t.Fatalf("unaffected scope inaccessible before lease expires: %v", err)
	}
	reply := sendControl(t, access, "renew-retained-host2", "set", fmt.Sprintf("client whalerein-session-fixture\nref %s\nkind device\ndevice dev1\nrevision 3\nttl 6000\nsession fixture\nsession_revision 2\npolicy_sequence 0\ndeadline_ms %d\nacl write 3 host2 whalerein/v1/h/host2/request\n", ref, expiry))
	if reply["stale"] == "1" {
		t.Fatal("valid remaining scope rejected as stale; its lease was not renewed")
	}
}

func TestNativeBrokerPagesManagedConnectionsBeyondFirstPage(t *testing.T) {
	fixture := newAuthPolicy()
	auth := httptest.NewServer(fixture)
	t.Cleanup(auth.Close)
	b := startBroker(t, freePort(t), auth.URL+"/internal/broker/connect", 30*time.Second)
	control := controlClient(t, b)
	expiry := time.Now().Add(time.Minute).UnixMilli()
	var oldestRef string
	for index := range 65 {
		session := fmt.Sprintf("page-%02d", index)
		id := "whalerein-session-" + session
		fixture.set("session:"+session, fmt.Sprintf(
			"whalerein/1\nok\nkind device\ndevice dev1\nrevision 1\nready 1\nsession %s 1 %d\n",
			session, expiry))
		conn, _, err := dial(t, b.address, id, "session:"+session, "fixture-token")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(conn.close)
		ref := nextConnectionRef(t, control, id)
		if index == 0 {
			oldestRef = ref
		}
	}
	first := sendControl(t, control, "first", "managed_snapshot", "")
	if first["before"] == "" {
		t.Fatal("managed snapshot did not advertise the next page")
	}
	second := sendControl(t, control, "second", "managed_snapshot", "before "+first["before"]+"\n")
	if second["before"] != "" || !strings.Contains(second["client"], " "+oldestRef+" ") {
		t.Fatal("managed snapshot did not include the oldest live connection on the final page")
	}
}
