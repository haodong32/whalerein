package ws

import (
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

// TestDrainUsageAdvancesSequenceAndMarksClosedFinalReading proves the
// transport-side contract the meter relies on: the first drain of a connection
// is sequence 1 (so its cumulative counters are the first interval), each later
// drain advances the sequence, and the connection's final reading is marked
// Closed with a sequence after every open reading. The meter can therefore
// re-baseline a reference whose baseline it lost without re-charging it, and
// release a closed baseline once the final reading is applied.
func TestDrainUsageAdvancesSequenceAndMarksClosedFinalReading(t *testing.T) {
	fixture := newAuthFixture()
	server := newTestServer(t, fixture)
	httpServer := httptest.NewServer(server.Handler())
	defer httpServer.Close()
	url := "ws" + strings.TrimPrefix(httpServer.URL, "http") + "/v1/ws"

	device := dial(t, url, "device-token")
	waitConnections(t, server, 1)
	writeFrame(t, device, Frame{Type: TypeSubscribe, MessageID: 1, Channel: "host/h/device/d/event"})
	_ = readFrame(t, device, TypeAck)

	first := server.DrainUsage()
	if len(first) != 1 || first[0].Closed || first[0].ConnSeq != 1 {
		t.Fatalf("first drain = %+v, want one open reading at sequence 1", first)
	}
	ref := first[0].Reference
	second := server.DrainUsage()
	if len(second) != 1 || second[0].Reference != ref || second[0].Closed || second[0].ConnSeq != 2 {
		t.Fatalf("second drain = %+v, want the same open reference at sequence 2", second)
	}
	if second[0].InBytes < first[0].InBytes || second[0].OutBytes < first[0].OutBytes {
		t.Fatalf("cumulative counters went backwards: first=%+v second=%+v", first[0], second[0])
	}

	_ = device.CloseNow()
	var closedSample UsageSample
	found := false
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) && !found {
		for _, sample := range server.DrainUsage() {
			if sample.Reference == ref && sample.Closed {
				closedSample, found = sample, true
			}
		}
		if !found {
			time.Sleep(5 * time.Millisecond)
		}
	}
	if !found {
		t.Fatal("closing the connection never produced a final Closed reading")
	}
	if closedSample.ConnSeq <= second[0].ConnSeq {
		t.Fatalf("closed reading sequence = %d, want greater than open sequence %d", closedSample.ConnSeq, second[0].ConnSeq)
	}
	if closedSample.InBytes < second[0].InBytes || closedSample.OutBytes < second[0].OutBytes {
		t.Fatalf("closed counters %+v below the previous open reading %+v", closedSample, second[0])
	}
	for _, sample := range server.DrainUsage() {
		if sample.Reference == ref {
			t.Fatalf("closed reference replayed after its final reading: %+v", sample)
		}
	}
}
