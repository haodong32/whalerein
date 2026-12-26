//go:build acceptance

package acceptance

import (
	"net/http"
	"os"
	"testing"
	"time"

	"google.golang.org/protobuf/proto"
)

// TestWebSocketTransportAcceptance drives the deployed Access node over the
// real WebSocket data plane. It replaces the retired WebSocket suite: every
// assertion is about the in-process transport contract, the durable grant and
// the revocation fence.
func TestWebSocketTransportAcceptance(t *testing.T) {
	s := newStack(t)
	host := s.hostClient(t)
	deviceA := s.deviceClient(t, 0)
	deviceB := s.deviceClient(t, 1)

	t.Run("identity and local channel authorization", func(t *testing.T) {
		ownResult, err := proto.Marshal(hostReadyResult(t, s.hostID, s.hostSigningKey))
		if err != nil {
			t.Fatalf("encode own result: %v", err)
		}
		if err := host.publish(t, hostChannel(s.hostID, "result"), ownResult); err != nil {
			t.Fatalf("own result publish: %v", err)
		}
		foreignResult, err := proto.Marshal(hostReadyResult(t, "other", s.hostSigningKey))
		if err != nil {
			t.Fatalf("encode foreign result: %v", err)
		}
		if err := host.publish(t, hostChannel("other", "result"), foreignResult); err == nil {
			t.Fatal("foreign host channel accepted")
		}
		host.close()
		host = s.hostClient(t)
		if err := host.subscribe(t, hostChannel("other", "request")); err == nil {
			t.Fatal("foreign host subscription accepted")
		}
		host.close()
		host = s.hostClient(t)
		if err := host.subscribe(t, "#"); err == nil {
			t.Fatal("wildcard subscription accepted")
		}
		host.close()
		host = s.hostClient(t)
		if err := deviceA.publish(t, deviceChannel(s.hostID, s.devices[1], "ack"), []byte("x")); err == nil {
			t.Fatal("foreign device ack accepted")
		}
		deviceA.close()
		deviceA = s.deviceClient(t, 0)
		if err := deviceA.subscribe(t, deviceChannel(s.hostID, s.devices[1], "event")); err == nil {
			t.Fatal("foreign device subscription accepted")
		}
	})

	t.Run("granted event is forwarded on the device channel", func(t *testing.T) {
		payload := eventPayload(s.hostID, s.devices[0])
		deadline := time.Now().Add(90 * time.Second)
		for {
			if err := host.publish(t, hostChannel(s.hostID, "event"), payload); err != nil {
				t.Fatalf("event publish: %v", err)
			}
			if received := deviceA.next(t, deviceChannel(s.hostID, s.devices[0], "event"), 10*time.Second); received != nil {
				if string(received) != string(payload) {
					t.Fatal("forwarded event differs")
				}
				return
			}
			if time.Now().After(deadline) {
				t.Fatal("grant was never admitted for event forwarding")
			}
		}
	})

	t.Run("warm events make no per-event grant loads", func(t *testing.T) {
		const hitsMetric = "grant_admission_hits_total"
		const loadsMetric = "grant_admission_loads_total"
		before := s.metrics(t, hitsMetric, loadsMetric)
		const events = 20
		for i := 0; i < events; i++ {
			payload := eventPayload(s.hostID, s.devices[0])
			if err := host.publish(t, hostChannel(s.hostID, "event"), payload); err != nil {
				t.Fatalf("event %d: %v", i, err)
			}
			if received := deviceA.next(t, deviceChannel(s.hostID, s.devices[0], "event"), 10*time.Second); received == nil {
				t.Fatalf("event %d not delivered", i)
			}
		}
		after := s.metrics(t, hitsMetric, loadsMetric)
		hits := after[hitsMetric] - before[hitsMetric]
		loads := after[loadsMetric] - before[loadsMetric]
		if hits < events {
			t.Fatalf("admission hits = %v, want >= %d", hits, events)
		}
		if loads != 0 {
			t.Fatalf("warm events performed %v grant loads", loads)
		}
	})

	t.Run("presence follows the current connection", func(t *testing.T) {
		if !s.waitOnline(t, 0, true) {
			t.Fatal("host never reported online")
		}
		host.close()
		if !s.waitOnline(t, 0, false) {
			t.Fatal("host stayed online after disconnect")
		}
		host = s.hostClient(t)
		if !s.waitOnline(t, 0, true) {
			t.Fatal("host did not return online after reconnect")
		}
	})

	t.Run("Access restart preserves live host presence", func(t *testing.T) {
		restart(t, os.Getenv("WHALEREIN_ACCEPTANCE_RESTART_ACCESS"))
		waitReady(t, s.accessURL)
		// The WebSocket transport is in-process: restarting Access closes live
		// connections and clears presence until peers reconnect.
		select {
		case <-host.closed:
		case <-time.After(10 * time.Second):
			t.Fatal("host connection stayed open across Access restart")
		}
		if s.hostOnline(t, 0) {
			t.Fatal("stale host presence survived Access restart")
		}
		host = s.hostClient(t)
		deviceA = s.deviceClient(t, 0)
		deviceB = s.deviceClient(t, 1)
		if !s.waitOnline(t, 0, true) {
			t.Fatal("host presence was not reconciled after Access restart")
		}
	})

	t.Run("revocation closes the transport and survives restarts", func(t *testing.T) {
		waitReady(t, s.accessURL)
		status, body := s.request(t, http.MethodDelete, "/v1/devices/"+s.devices[0], s.adminToken)
		if status != http.StatusNoContent {
			t.Fatalf("revoke status %d: %s", status, body)
		}
		// The fenced device connection is closed by the transport.
		select {
		case <-deviceA.closed:
		case <-time.After(10 * time.Second):
			t.Fatal("revoked device connection stayed open")
		}
		// Existing subscriptions stop receiving forwarded events.
		if err := host.publish(t, hostChannel(s.hostID, "event"), eventPayload(s.hostID, s.devices[0])); err != nil {
			t.Fatalf("event publish after revoke: %v", err)
		}
		if deviceA.next(t, deviceChannel(s.hostID, s.devices[0], "event"), 5*time.Second) != nil {
			t.Fatal("revoked device still received an event")
		}
		// Stored credentials cannot open a new connection.
		if err := tryDeviceHandshake(s.wsAddr, s.devices[0], s.tokens[0]); err == nil {
			t.Fatal("revoked device reconnected")
		}
		// Other grants remain usable.
		if err := deviceB.publishWithCorrelation(t, deviceChannel(s.hostID, s.devices[1], "read"), "grant-check", nil); err != nil {
			t.Fatalf("unrelated grant lost after revoke: %v", err)
		}
		// Revocation survives an Access restart.
		restart(t, os.Getenv("WHALEREIN_ACCEPTANCE_RESTART_ACCESS"))
		waitReady(t, s.accessURL)
		host = s.hostClient(t)
		if err := host.publish(t, hostChannel(s.hostID, "event"), eventPayload(s.hostID, s.devices[0])); err != nil {
			t.Fatalf("event publish after restart: %v", err)
		}
		if err := tryDeviceHandshake(s.wsAddr, s.devices[0], s.tokens[0]); err == nil {
			t.Fatal("revocation did not survive the Access restart")
		}
	})
}
