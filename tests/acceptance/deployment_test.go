//go:build acceptance

package acceptance

import (
	"bytes"
	"context"
	"database/sql"
	"net/http"
	"strings"
	"testing"
	"time"
)

// TestAccessRestartKeepsInFlightRequestDurable proves an Access restart does
// not settle an in-flight request or clear its durable body: the node resumes
// reading the same SQLite state after the container comes back.
//
// A write-failure drill (a read-only or full database) is covered
// deterministically by the store fault-injection tests, because a container has
// no portable per-test disk quota. See docs/deploy.md#backup-and-restore-validation.
func TestAccessRestartKeepsInFlightRequestDurable(t *testing.T) {
	s := newStack(t)
	device := s.devices[0]
	token := s.tokens[0]
	requestID := uniqueID("accept-inflight")
	inFlightBody := []byte("ciphertext-in-flight")
	s.withStoppedDatabase(t, func(db *sql.DB) {
		insertRequest(t, db, s.hostID, device, requestID, "", 3, "host_accepted", time.Now().Add(time.Hour), "published", inFlightBody, nil)
		var initialStatus string
		if err := db.QueryRowContext(context.Background(), "SELECT status FROM requests WHERE request_id=$1", requestID).Scan(&initialStatus); err != nil {
			t.Fatalf("read request status: %v", err)
		}
		if initialStatus != "host_accepted" {
			t.Fatalf("request status before restart = %q", initialStatus)
		}
	})

	restart(t, s.restartAccess)
	waitReady(t, s.accessURL)

	if state, status := requestState(t, s, token, requestID); status != http.StatusOK {
		t.Fatalf("request read after restart = %d", status)
	} else if state.GetStatus().String() != "host_accepted" {
		t.Fatalf("request status after restart = %s, want host_accepted (not falsely settled)", state.GetStatus())
	}
	s.withStoppedDatabase(t, func(db *sql.DB) {
		var statusName string
		var body []byte
		if err := db.QueryRowContext(context.Background(), "SELECT status, request_body FROM requests WHERE request_id=$1", requestID).Scan(&statusName, &body); err != nil {
			t.Fatalf("read request after restart: %v", err)
		}
		if statusName != "host_accepted" {
			t.Fatalf("request status after restart = %q, want host_accepted (not falsely settled)", statusName)
		}
		if !bytes.Equal(body, inFlightBody) {
			t.Fatalf("request body after restart = %q, want durable body", body)
		}
	})
}

// TestRevocationFenceSurvivesRestart proves a successful revoke is a durable
// fence, not just an in-memory denial: the grant, the device revocation
// generation and the rejected credential all survive an Access restart.
func TestRevocationFenceSurvivesRestart(t *testing.T) {
	s := newStack(t)
	device := s.devices[0]
	token := s.tokens[0]

	if status, body := s.request(t, http.MethodDelete, "/v1/devices/"+device, s.adminToken); status != http.StatusNoContent {
		t.Fatalf("revoke status %d: %s", status, body)
	}
	var generation int64
	s.withStoppedDatabase(t, func(db *sql.DB) {
		var revoked int
		if err := db.QueryRowContext(context.Background(), "SELECT revoked_at IS NOT NULL FROM grants WHERE host_id=$1 AND device_id=$2", s.hostID, device).Scan(&revoked); err != nil {
			t.Fatalf("read durable grant revocation: %v", err)
		}
		if revoked == 0 {
			t.Fatal("successful revoke did not persist revoked_at")
		}
		if err := db.QueryRowContext(context.Background(), "SELECT revocation_generation FROM devices WHERE device_id=$1", device).Scan(&generation); err != nil {
			t.Fatalf("read device revocation generation: %v", err)
		}
		if generation < 1 {
			t.Fatalf("device revocation generation = %d, want a durable fence", generation)
		}
	})
	if err := tryDeviceHandshake(s.wsAddr, device, token); err == nil {
		t.Fatal("revoked device credential was still accepted")
	}

	restart(t, s.restartAccess)
	waitReady(t, s.accessURL)

	if err := tryDeviceHandshake(s.wsAddr, device, token); err == nil {
		t.Fatal("revoked device credential was still accepted after restart")
	}
	s.withStoppedDatabase(t, func(db *sql.DB) {
		if err := db.QueryRowContext(context.Background(), "SELECT revocation_generation FROM devices WHERE device_id=$1", device).Scan(&generation); err != nil {
			t.Fatalf("read generation after restart: %v", err)
		}
		if generation < 1 {
			t.Fatalf("revocation generation after restart = %d, want a durable fence", generation)
		}
	})
}

// TestGracefulShutdownAndLogRotation proves the deployment stop contract:
// Access receives SIGTERM, shuts down inside the documented 10 s budget (well
// before Docker's SIGKILL), reports a clean exit, leaves in-flight durable state
// untouched, and never writes credentials to its container log. The container
// log configuration is bounded so logs cannot grow without limit.
func TestGracefulShutdownAndLogRotation(t *testing.T) {
	s := newStack(t)
	s.stopAccess = requireConfig(t, "WHALEREIN_ACCEPTANCE_STOP_ACCESS", s.stopAccess)
	s.startAccess = requireConfig(t, "WHALEREIN_ACCEPTANCE_START_ACCESS", s.startAccess)

	config := logConfig(t, s.accessContainer)
	if config["Type"] != "json-file" {
		t.Fatalf("log driver = %q, want json-file", config["Type"])
	}
	if config["max-size"] != "10m" || config["max-file"] != "3" {
		t.Fatalf("log rotation = max-size %q, max-file %q; want 10m/3", config["max-size"], config["max-file"])
	}

	requestID := uniqueID("accept-shutdown")
	s.withStoppedDatabase(t, func(db *sql.DB) {
		insertRequest(t, db, s.hostID, s.devices[0], requestID, "", 3, "host_accepted", time.Now().Add(time.Hour), "published", []byte("durable-body"), nil)
	})

	// Keep a client polling the in-flight request while SIGTERM arrives.
	polling := make(chan struct{})
	stopPolling := make(chan struct{})
	device := s.devices[0]
	go func() {
		defer close(polling)
		poller := &wsClient{}
		poller.connect(t, s.wsAddr, "whalerein-device-"+device, "device:"+device, s.tokens[0])
		defer poller.close()
		for {
			select {
			case <-stopPolling:
				return
			default:
			}
			// The shutdown under test closes this connection; that teardown is the
			// poll loop's stop condition, not a failure.
			if _, _, err := poller.readRequestTolerant(t, s.hostID, device, requestID, 2*time.Second); err != nil {
				return
			}
			time.Sleep(50 * time.Millisecond)
		}
	}()

	elapsed, err := runCommand(t, s.stopAccess)
	close(stopPolling)
	if err != nil {
		t.Fatalf("SIGTERM shutdown: %v", err)
	}
	<-polling
	if elapsed > 15*time.Second {
		t.Fatalf("SIGTERM shutdown took %s; the 10 s application budget was not honored", elapsed)
	}
	if exit := inspectContainer(t, s.accessContainer, "{{.State.ExitCode}}"); exit != "0" {
		t.Fatalf("Access exit code = %s, want 0 (137 means SIGKILL won the grace race)", exit)
	}
	logs := containerLogs(t, s.accessContainer)
	if !strings.Contains(logs, "access stopped") {
		t.Fatalf("shutdown log is missing the graceful stop record:\n%s", logs)
	}
	for _, secret := range []string{s.adminToken, s.provisioningToken, s.hostToken, s.tokens[0], s.tokens[1]} {
		if secret != "" && strings.Contains(logs, secret) {
			t.Fatal("container log contains a credential")
		}
	}

	t.Cleanup(func() {
		runCommandBestEffort(s.startAccess)
	})
	restart(t, s.startAccess)
	waitReady(t, s.accessURL)

	s.withStoppedDatabase(t, func(db *sql.DB) {
		var status string
		var body []byte
		if err := db.QueryRowContext(context.Background(), "SELECT status, request_body FROM requests WHERE request_id=$1", requestID).Scan(&status, &body); err != nil {
			t.Fatalf("read durable request: %v", err)
		}
		if status != "host_accepted" || !bytes.Equal(body, []byte("durable-body")) {
			t.Fatalf("shutdown changed in-flight state: status=%q body=%q", status, body)
		}
	})
}
