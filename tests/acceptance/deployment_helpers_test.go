//go:build acceptance

package acceptance

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	_ "modernc.org/sqlite"
)

// The suite drives a real deployment whose durable state is one node-local
// SQLite database. The Compose acceptance override exposes that file on the
// host, so the test seeds and inspects state through the same WAL database
// Access uses. It never starts Access itself: every assertion is against the
// deployed containers.

func uniqueID(prefix string) string {
	return fmt.Sprintf("%s-%d", prefix, time.Now().UnixNano())
}

// unixMilli matches the integer-millisecond timestamp representation of the
// SQLite schema.
func unixMilli(at time.Time) int64 {
	return at.UTC().UnixMilli()
}

func currentMilli() int64 {
	return unixMilli(time.Now())
}

// databasePath returns the host path of the acceptance deployment's SQLite
// file. WHALEREIN_ACCEPTANCE_DATABASE wins; otherwise the file is derived from
// the directory the Compose acceptance override mounted.
func databasePath(t *testing.T) string {
	t.Helper()
	if path := strings.TrimSpace(os.Getenv("WHALEREIN_ACCEPTANCE_DATABASE")); path != "" {
		return path
	}
	directory := strings.TrimSpace(os.Getenv("WHALEREIN_ACCEPTANCE_DATA_DIR"))
	if directory == "" {
		t.Fatalf("WHALEREIN_ACCEPTANCE_DATA_DIR or WHALEREIN_ACCEPTANCE_DATABASE is required for the deployment acceptance suite; see docs/testing.md#deployment-acceptance")
	}
	return filepath.Join(directory, "access.db")
}

// openDatabase opens one SQLite database with the same pragmas the Access node
// uses. WAL lets the test write while Access serves the same file.
func openDatabase(t *testing.T, path string) *sql.DB {
	t.Helper()
	if _, err := os.Stat(path); err != nil {
		t.Fatalf("acceptance database %s is not readable: %v", path, err)
	}
	dsn := "file:" + path + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)&_pragma=foreign_keys(ON)"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		t.Fatalf("open acceptance database: %v", err)
	}
	t.Cleanup(func() { _ = db.Close() })
	if err := db.PingContext(context.Background()); err != nil {
		t.Fatalf("ping acceptance database: %v", err)
	}
	return db
}

// seedGrant writes one paired Host/device credential and grant. It is the
// deployment fixture equivalent of an earlier successful pairing, and it stays
// outside the product so a line case can start from a real durable grant.
func seedGrant(t *testing.T, db *sql.DB, hostID, deviceID, token string) {
	t.Helper()
	ctx := context.Background()
	hash := sha256.Sum256([]byte(token))
	statements := []struct {
		statement string
		args      []any
	}{
		{"INSERT INTO hosts (host_id) VALUES ($1) ON CONFLICT DO NOTHING", []any{hostID}},
		{"INSERT INTO devices (device_id, public_key_fingerprint) VALUES ($1, '') ON CONFLICT DO NOTHING", []any{deviceID}},
		{"INSERT INTO device_credentials (auth_hash, device_id) VALUES ($1, $2) ON CONFLICT DO NOTHING", []any{hash[:], deviceID}},
		{"INSERT INTO grants (host_id, device_id) VALUES ($1, $2) ON CONFLICT DO NOTHING", []any{hostID, deviceID}},
	}
	for _, entry := range statements {
		if _, err := db.ExecContext(ctx, entry.statement, entry.args...); err != nil {
			t.Fatalf("seed %q: %v", entry.statement, err)
		}
	}
}

// insertRequest writes one durable request row. Command rows (non-empty
// command_id) are deduplication records; query rows (empty command_id, kind 1
// or 2) are disposable request metadata.
func insertRequest(t *testing.T, db *sql.DB, hostID, deviceID, requestID, commandID string, kind int, status string, expiresAt time.Time, forwardState string, requestBody, resultBody []byte) {
	t.Helper()
	published := 0
	if forwardState != "pending" {
		published = 1
	}
	_, err := db.ExecContext(context.Background(), `
		INSERT INTO requests (
			request_id, host_id, device_id, command_id, kind, status,
			request_body, result_body, expires_at, forward_state, forward_after, published_once,
			result_limit_bytes,
			grant_generation, revocation_generation, device_revocation_generation
		) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,0,0,0)`,
		requestID, hostID, deviceID, commandID, kind, status,
		nullBytes(requestBody), nullBytes(resultBody), unixMilli(expiresAt),
		forwardState, currentMilli(), published, resultLimitBytes)
	if err != nil {
		t.Fatalf("insert request %s: %v", requestID, err)
	}
}

// resultLimitBytes is the packaged default result bound. The request read path
// only returns a retained result body when the row records a positive bound, so
// a fixture row without it reads as an empty result.
const resultLimitBytes = 16 << 20

// nullBytes keeps an empty body an empty BLOB instead of SQL NULL.
func nullBytes(body []byte) []byte {
	if body == nil {
		return []byte{}
	}
	return body
}

// applyRestoreInvalidation is the documented post-restore invalidation from
// deploy/README.md, in the node-local SQLite dialect. It runs only against a
// restored scratch copy.
const restoreInvalidationSQL = `
BEGIN;
UPDATE grants SET revoked_at = COALESCE(revoked_at, unixepoch()*1000),
                  replayed_at = NULL, updated_at = unixepoch()*1000;
DELETE FROM device_credentials;
DELETE FROM pairing_operations;
UPDATE pairing_tokens SET used_at = COALESCE(used_at, unixepoch()*1000), updated_at = unixepoch()*1000;
UPDATE requests SET forward_state = 'none',
    status = CASE WHEN status IN ('received', 'host_accepted') THEN 'unknown' ELSE status END,
    updated_at = unixepoch()*1000;
COMMIT;`

// snapshotDatabase writes one consistent copy of the live database. VACUUM
// INTO takes a read snapshot, so it is safe while Access is serving the same
// WAL database.
func snapshotDatabase(t *testing.T, source *sql.DB, destination string) {
	t.Helper()
	if err := os.Remove(destination); err != nil && !os.IsNotExist(err) {
		t.Fatalf("clear previous snapshot: %v", err)
	}
	if _, err := source.ExecContext(context.Background(), `VACUUM INTO $1`, destination); err != nil {
		t.Fatalf("snapshot database: %v", err)
	}
}

// deviceForToken finds the device identity paired with a device permit.
func (s *stack) deviceForToken(token string) (string, bool) {
	for index, candidate := range s.tokens {
		if candidate == token && index < len(s.devices) {
			return s.devices[index], true
		}
	}
	return "", false
}

// deviceWS opens a device WebSocket for a permit and registers cleanup.
func (s *stack) deviceWS(t *testing.T, token string) (*wsClient, string) {
	t.Helper()
	device, ok := s.deviceForToken(token)
	if !ok {
		t.Fatalf("no device is paired with the supplied permit")
	}
	client := &wsClient{}
	client.connect(t, s.wsAddr, "whalerein-device-"+device, "device:"+device, token)
	t.Cleanup(client.close)
	return client, device
}

// requestState reads one durable request over the WebSocket request lane.
func requestState(t *testing.T, s *stack, token, requestID string) (*whalereinv1.RequestState, int) {
	t.Helper()
	client, device := s.deviceWS(t, token)
	state, code := client.readRequestWS(t, s.hostID, device, requestID)
	if state == nil {
		t.Fatalf("request %s read timed out (code %d)", requestID, code)
	}
	return state, http.StatusOK
}

func waitFor(t *testing.T, timeout time.Duration, description string, condition func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if condition() {
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", description)
}

func dockerOutput(t *testing.T, args ...string) string {
	t.Helper()
	output, err := exec.Command("docker", args...).CombinedOutput()
	if err != nil {
		t.Fatalf("docker %s: %v (%s)", strings.Join(args, " "), err, output)
	}
	return strings.TrimSpace(string(output))
}

func inspectContainer(t *testing.T, container, format string) string {
	t.Helper()
	return dockerOutput(t, "inspect", "--format", format, container)
}

func containerLogs(t *testing.T, container string) string {
	t.Helper()
	return dockerOutput(t, "logs", container)
}

func logConfig(t *testing.T, container string) map[string]string {
	t.Helper()
	var raw map[string]any
	if err := json.Unmarshal([]byte(inspectContainer(t, container, "{{json .HostConfig.LogConfig}}")), &raw); err != nil {
		t.Fatalf("decode log config: %v", err)
	}
	config := map[string]string{}
	for key, value := range raw["Config"].(map[string]any) {
		config[key] = fmt.Sprint(value)
	}
	config["Type"] = fmt.Sprint(raw["Type"])
	return config
}

func requireConfig(t *testing.T, key, value string) string {
	t.Helper()
	if strings.TrimSpace(value) == "" {
		t.Fatalf("%s is required for this deployment acceptance case; see docs/testing.md#deployment-acceptance", key)
	}
	return value
}

func repositoryRoot() string {
	working, err := os.Getwd()
	if err != nil {
		return "."
	}
	return filepath.Clean(filepath.Join(working, "..", ".."))
}

func runCommandBestEffort(command string) {
	parts := strings.Fields(command)
	if len(parts) == 0 {
		return
	}
	child := exec.Command(parts[0], parts[1:]...)
	child.Dir = repositoryRoot()
	_ = child.Run()
}

// tryDeviceHandshake attempts one WebSocket handshake without failing the
// test, so a caller can assert that a revoked credential is refused before the
// upgrade.
func tryDeviceHandshake(endpoint, device, token string) error {
	url := "ws://" + endpoint + "/v1/ws"
	header := http.Header{}
	header.Set("Authorization", "Bearer "+token)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	conn, response, err := websocket.Dial(ctx, url, &websocket.DialOptions{
		Subprotocols: []string{wsSubprotocol},
		HTTPHeader:   header,
	})
	if err != nil {
		if response != nil {
			return fmt.Errorf("handshake status %d", response.StatusCode)
		}
		return err
	}
	return conn.CloseNow()
}
