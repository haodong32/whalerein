package broker

import (
	"bytes"
	"context"
	"testing"
)

func TestControlRawEventSinkSeesUsageBeforeLifecycleParsing(t *testing.T) {
	control, err := NewControl(func(context.Context, string, []byte) error { return nil })
	if err != nil {
		t.Fatal(err)
	}
	var raws [][]byte
	control.SetRawEventSink(func(payload []byte) { raws = append(raws, append([]byte(nil), payload...)) })
	var got *Notification
	control.SetNotification(func(notification *Notification) { got = notification })

	usage := []byte("whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 0123456789abcdef:1 1 2 1\ncount 1\n")
	if !control.HandleMessage(ControlEventFilter, usage) {
		t.Fatal("usage event topic not handled")
	}
	if len(raws) != 1 || !bytes.Equal(raws[0], usage) {
		t.Fatalf("raw payloads = %q", raws)
	}
	if got != nil {
		t.Fatalf("sequenceless usage event became a lifecycle notification: %+v", got)
	}

	connected := []byte("whalerein/1\nseq 4\nevent connected\nkind host\nhost h1\nconn 7\n")
	control.HandleMessage(ControlEventFilter, connected)
	if len(raws) != 2 || got == nil || got.Sequence != 4 {
		t.Fatalf("raws = %d notification = %+v", len(raws), got)
	}

	control.SetRawEventSink(nil)
	control.HandleMessage(ControlEventFilter, usage)
	if len(raws) != 2 {
		t.Fatalf("nil sink still received %d raw events", len(raws))
	}
}

func TestServiceControlEventSinkDelegates(t *testing.T) {
	service := testService(t, &fakeConnector{})
	var got []byte
	service.SetControlEventSink(func(payload []byte) { got = append([]byte(nil), payload...) })
	service.HandleMessage(Message{Topic: ControlEventFilter, Payload: []byte("whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\ncount 0\n")})
	if len(got) == 0 {
		t.Fatal("service sink did not receive the control event")
	}
	service.control = nil
	service.SetControlEventSink(func([]byte) { t.Fatal("sink installed without a control client") })
}
