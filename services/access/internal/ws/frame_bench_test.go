package ws

import (
	"bytes"
	"testing"
)

func BenchmarkFrameEncodeDecode(b *testing.B) {
	for _, size := range []struct {
		name  string
		bytes int
	}{
		{"256B_Control", 256},
		{"4KB_Delta", 4 << 10},
		{"64KB_Bulk", 64 << 10},
	} {
		frame := Frame{
			Type:        TypeDeliver,
			Flags:       1,
			MessageID:   42,
			Deadline:    1_700_000_000_000,
			Channel:     "whalerein/v1/host/host-001/dev/dev-001/events",
			Correlation: "req-1234567890",
			Body:        bytes.Repeat([]byte{'a'}, size.bytes),
		}
		encoded, err := Encode(frame)
		if err != nil {
			b.Fatal(err)
		}
		b.Run("Encode_"+size.name, func(b *testing.B) {
			b.SetBytes(int64(len(encoded)))
			b.ReportAllocs()
			for b.Loop() {
				if _, err := Encode(frame); err != nil {
					b.Fatal(err)
				}
			}
		})
		b.Run("Decode_"+size.name, func(b *testing.B) {
			b.SetBytes(int64(len(encoded)))
			b.ReportAllocs()
			for b.Loop() {
				if _, err := Decode(encoded, MaxFrameSize); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
