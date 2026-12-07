package meter

import (
	"errors"
	"fmt"
	"strings"
	"testing"
)

func validUsageEvent() string {
	return "whalerein/1\n" +
		"event usage\n" +
		"epoch 0123456789abcdef\n" +
		"flush 7\n" +
		"meter host host-1 - 3 0123456789abcdef:3 100 200 1\n" +
		"meter device host-1 device-1 4 0123456789abcdef:4 5 6 2\n" +
		"count 2\n"
}

func TestParseEventAcceptsTheProducerGrammar(t *testing.T) {
	event, err := ParseEvent([]byte(validUsageEvent()))
	if err != nil {
		t.Fatal(err)
	}
	if event.Epoch != "0123456789abcdef" || event.Flush != 7 || len(event.Samples) != 2 {
		t.Fatalf("event = %+v", event)
	}
	host := event.Samples[0]
	if host.Kind != KindHost || host.HostID != "host-1" || host.DeviceID != "" ||
		host.ConnID != 3 || host.Reference != "0123456789abcdef:3" ||
		host.InBytes != 100 || host.OutBytes != 200 || host.ConnSeq != 1 {
		t.Fatalf("host sample = %+v", host)
	}
	device := event.Samples[1]
	if device.Kind != KindDevice || device.DeviceID != "device-1" || device.ConnSeq != 2 {
		t.Fatalf("device sample = %+v", device)
	}
}

func TestParseEventAcceptsAnEmptyMeterListAndUnknownLines(t *testing.T) {
	payload := "whalerein/1\r\nevent usage\nfuture field value\nepoch 0123456789abcdef\nflush 9\nunknown\ncount 0\n"
	event, err := ParseEvent([]byte(payload))
	if err != nil {
		t.Fatal(err)
	}
	if len(event.Samples) != 0 || event.Flush != 9 {
		t.Fatalf("event = %+v", event)
	}
}

func TestParseEventIgnoresOtherControlEvents(t *testing.T) {
	_, err := ParseEvent([]byte("whalerein/1\nevent disconnected\nkind host\n"))
	if !errors.Is(err, ErrNotUsage) {
		t.Fatalf("err = %v", err)
	}
}

func TestParseEventRejectsMalformedInput(t *testing.T) {
	valid := validUsageEvent()
	var many strings.Builder
	many.WriteString("whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\n")
	for index := 0; index < MaxMeterLines+1; index++ {
		fmt.Fprintf(&many, "meter host host-1 - %d 0123456789abcdef:%d 1 1 1\n", index, index)
	}
	fmt.Fprintf(&many, "count %d\n", MaxMeterLines+1)

	cases := []struct {
		name    string
		payload string
	}{
		{"empty", ""},
		{"oversized", strings.Repeat("x", MaxEventBytes+1)},
		{"missing banner", "event usage\n"},
		{"wrong banner", "whalerein/2\nevent usage\n"},
		{"missing event", "whalerein/1\nepoch 0123456789abcdef\nflush 1\ncount 0\n"},
		{"event arity", "whalerein/1\nevent usage extra\n"},
		{"duplicate event", "whalerein/1\nevent usage\nevent usage\n"},
		{"missing epoch", "whalerein/1\nevent usage\nflush 1\ncount 0\n"},
		{"short epoch", "whalerein/1\nevent usage\nepoch abc\nflush 1\ncount 0\n"},
		{"non-hex epoch", "whalerein/1\nevent usage\nepoch 0123456789abcdeg\nflush 1\ncount 0\n"},
		{"duplicate epoch", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nepoch 0123456789abcdef\nflush 1\ncount 0\n"},
		{"missing flush", "whalerein/1\nevent usage\nepoch 0123456789abcdef\ncount 0\n"},
		{"bad flush", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush x\ncount 0\n"},
		{"duplicate flush", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nflush 2\ncount 0\n"},
		{"meter before epoch", "whalerein/1\nevent usage\nmeter host h - 1 0123456789abcdef:1 1 1 1\nepoch 0123456789abcdef\nflush 1\ncount 1\n"},
		{"meter arity", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 0123456789abcdef:1 1 1\ncount 1\n"},
		{"bad kind", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter access h - 1 0123456789abcdef:1 1 1 1\ncount 1\n"},
		{"host without id", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host - - 1 0123456789abcdef:1 1 1 1\ncount 1\n"},
		{"device without id", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter device h - 1 0123456789abcdef:1 1 1 1\ncount 1\n"},
		{"long identity", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host " + strings.Repeat("h", maxIdentityLen+1) + " - 1 0123456789abcdef:1 1 1 1\ncount 1\n"},
		{"bad conn id", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - x 0123456789abcdef:1 1 1 1\ncount 1\n"},
		{"bad reference", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 nope 1 1 1\ncount 1\n"},
		{"reference epoch mismatch", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 fedcba9876543210:1 1 1 1\ncount 1\n"},
		{"reference id mismatch", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 0123456789abcdef:2 1 1 1\ncount 1\n"},
		{"bad in bytes", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 0123456789abcdef:1 x 1 1\ncount 1\n"},
		{"bad out bytes", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 0123456789abcdef:1 1 x 1\ncount 1\n"},
		{"zero connection sequence", "whalerein/1\nevent usage\nepoch 0123456789abcdef\nflush 1\nmeter host h - 1 0123456789abcdef:1 1 1 0\ncount 1\n"},
		{"missing count", strings.Replace(valid, "count 2\n", "", 1)},
		{"count mismatch", strings.Replace(valid, "count 2\n", "count 3\n", 1)},
		{"duplicate count", valid + "count 2\n"},
		{"bad count", strings.Replace(valid, "count 2\n", "count x\n", 1)},
		{"too many meter lines", many.String()},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, err := ParseEvent([]byte(tc.payload)); err == nil {
				t.Fatalf("malformed payload accepted")
			}
		})
	}
}

func TestParseEventUppercaseHexEpochIsAccepted(t *testing.T) {
	payload := "whalerein/1\nevent usage\nepoch 0123456789ABCDEF\nflush 0\nmeter host h - 1 0123456789ABCDEF:1 0 0 1\ncount 1\n"
	if _, err := ParseEvent([]byte(payload)); err != nil {
		t.Fatalf("uppercase epoch rejected: %v", err)
	}
}

func TestValidEpoch(t *testing.T) {
	if validEpoch("0123456789abcde") || validEpoch("0123456789abcdef0") || validEpoch("0123456789abcdeZ") {
		t.Fatal("invalid epoch accepted")
	}
}
