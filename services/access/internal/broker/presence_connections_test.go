package broker

import "testing"

// The WebSocket transport reports its authenticated connection so the query
// lane can bind a transient waiter to it. Dropping the connection removes the
// reference immediately.
func TestWebSocketDeviceConnectionsAreQueryable(t *testing.T) {
	p := newPresence()
	ref := ConnectionRef{Epoch: "42", ID: 7}
	p.NoteDeviceConnection("d1", ref, "session-1")
	if session, active := p.DeviceConnectionSession("d1", ref); !active || session != "session-1" {
		t.Fatalf("connection not recorded: session=%q active=%v", session, active)
	}
	p.DropDeviceConnection("d1", ref)
	if _, active := p.DeviceConnectionSession("d1", ref); active {
		t.Fatal("a dropped connection is still active")
	}
}

// An invalid reference is never recorded, so a forged frame stamp cannot bind a
// waiter.
func TestInvalidDeviceConnectionRefIsIgnored(t *testing.T) {
	p := newPresence()
	p.NoteDeviceConnection("d1", ConnectionRef{}, "session-1")
	if refs := p.DeviceConnectionRefs("d1"); len(refs) != 0 {
		t.Fatalf("invalid ref recorded: %+v", refs)
	}
}
