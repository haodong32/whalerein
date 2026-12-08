package broker

import (
	"context"
	"strconv"
	"strings"
	"testing"
)

func newBlockControlService(t *testing.T, reply string) (*Service, *string) {
	t.Helper()
	var control *Control
	last := ""
	publish := func(_ context.Context, topic string, payload []byte) error {
		if topic != ControlRequestTopic {
			t.Fatalf("topic = %q", topic)
		}
		last = string(payload)
		if reply != "" {
			control.HandleMessage(ControlReplyFilter,
				[]byte("whalerein/1\nid "+controlRequestID(t, payload)+"\n"+reply))
		}
		return nil
	}
	var err error
	control, err = NewControl(publish)
	if err != nil {
		t.Fatal(err)
	}
	presence := NewPresence(0, nil, nil)
	return &Service{control: control, presence: presence}, &last
}

func TestKickUsernameTargetsOnlyDeviceAndSessionPrincipals(t *testing.T) {
	service, last := newBlockControlService(t, "ok\nseq 1\n")
	if err := service.KickUsername(context.Background(), "device:d1"); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(*last, "op kick\nusername device:d1\n") {
		t.Fatalf("device kick payload = %q", *last)
	}
	if err := service.KickUsername(context.Background(), "session:s1"); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(*last, "op kick\nusername session:s1\n") {
		t.Fatalf("session kick payload = %q", *last)
	}
	for _, username := range []string{"", "host:h1", "device:"} {
		if err := service.KickUsername(context.Background(), username); err == nil {
			t.Fatalf("accepted kick username %q", username)
		}
	}
}

func TestPushBlockSetUsesSetAndClearOps(t *testing.T) {
	service, last := newBlockControlService(t, "ok\napplied 2\nentries 2\nrevision 7\n")
	set := []string{
		"principal device d1 1900000000000 7",
		"principal session s1 1900000000000 7",
	}
	if err := service.PushBlockSet(context.Background(), false, set); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(*last, "op block set\nprincipal device d1 1900000000000 7\nprincipal session s1 1900000000000 7\n") {
		t.Fatalf("set payload = %q", *last)
	}
	if err := service.PushBlockSet(context.Background(), true, []string{"principal device d1 0 8"}); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(*last, "op block clear\nprincipal device d1 0 8\n") {
		t.Fatalf("clear payload = %q", *last)
	}
	if err := service.PushBlockSet(context.Background(), true, nil); err != nil {
		t.Fatal(err)
	}
	if strings.Contains(*last, "principal") {
		t.Fatalf("whole clear carried principals: %q", *last)
	}
}

func TestPushBlockSetReportsBrokerRefusal(t *testing.T) {
	service, _ := newBlockControlService(t, "error invalid_argument bad principal\n")
	if err := service.PushBlockSet(context.Background(), false,
		[]string{"principal device d1 1 1"}); err == nil {
		t.Fatal("broker refusal was ignored")
	}
}

func TestBrokerEpochFollowsPresence(t *testing.T) {
	service, _ := newBlockControlService(t, "")
	if got := service.BrokerEpoch(); got != "" {
		t.Fatalf("initial epoch = %q", got)
	}
	service.presence.SetBrokerEpoch("broker-1")
	if got := service.BrokerEpoch(); got != "broker-1" {
		t.Fatalf("epoch = %q", got)
	}
}

func TestPushBlockSetChunksAnOversizedSet(t *testing.T) {
	var control *Control
	payloads := make([]string, 0, 4)
	publish := func(_ context.Context, topic string, payload []byte) error {
		if topic != ControlRequestTopic {
			t.Fatalf("topic = %q", topic)
		}
		payloads = append(payloads, string(payload))
		control.HandleMessage(ControlReplyFilter,
			[]byte("whalerein/1\nid "+controlRequestID(t, payload)+"\nok\nentries 4096\n"))
		return nil
	}
	var err error
	control, err = NewControl(publish)
	if err != nil {
		t.Fatal(err)
	}
	service := &Service{control: control, presence: NewPresence(0, nil, nil)}

	principals := make([]string, 0, 4000)
	for index := 0; index < 4000; index++ {
		principals = append(principals, "principal device device-with-a-readable-identifier-"+strconv.Itoa(index)+" 1900000000000 7")
	}
	if err := service.PushBlockSet(context.Background(), false, principals); err != nil {
		t.Fatal(err)
	}
	if len(payloads) < 2 {
		t.Fatalf("oversized set used %d control requests", len(payloads))
	}
	lines := 0
	for _, payload := range payloads {
		if len(payload) > 240<<10 {
			t.Fatalf("control payload is %d bytes", len(payload))
		}
		for _, line := range strings.Split(payload, "\n") {
			if strings.HasPrefix(line, "principal ") {
				lines++
			}
		}
	}
	if lines != len(principals) {
		t.Fatalf("sent %d principal lines, want %d", lines, len(principals))
	}
}
