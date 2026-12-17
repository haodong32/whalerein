package identifier

import (
	"strings"
	"testing"
)

func TestRoutingIdentifiersAreChannelAndBearerSafe(t *testing.T) {
	for _, value := range []string{
		"host-1", "studio.mac", "host@1", "host=1", "host~1", "host!1",
		"team?mac", "team%20mac", "team&mac", "team;mac", strings.Repeat("h", 200),
	} {
		if !ValidHostID(value) || !ValidHostIDPath(value) {
			t.Fatalf("valid Host ID rejected: %q", value)
		}
	}
	for _, value := range []string{
		"device-1", "device:1", "device@1", "device=1", "device~1",
		"dev?1", "dev%201", "dev&1", "dev;1", strings.Repeat("d", 200),
	} {
		if !ValidDeviceID(value) || !ValidDeviceIDPath(value) {
			t.Fatalf("valid Device ID rejected: %q", value)
		}
	}
	for _, value := range []string{"", "host|1", "host/1", "host#1", "host+1", "host*1", "host:1", "host id", "host\tid", "host\nid", ".", "..", `a\b`, strings.Repeat("h", 201), "hôst"} {
		if ValidHostID(value) {
			t.Fatalf("invalid Host ID accepted: %q", value)
		}
	}
	for _, value := range []string{"", "device|1", "device/1", "device#1", "device+1", "device*1", "device id", "device\tid", "device\nid", ".", "..", `a\b`, strings.Repeat("d", 201), "dé"} {
		if ValidDeviceID(value) {
			t.Fatalf("invalid Device ID accepted: %q", value)
		}
	}
	for _, value := range []string{".", "..", "a\\b"} {
		if ValidHostID(value) || ValidHostIDPath(value) || ValidDeviceID(value) || ValidDeviceIDPath(value) {
			t.Fatalf("path-unsafe routing ID accepted: %q", value)
		}
	}
	// A Device ID may contain ':', a Host ID may not (bearer delimiter).
	if !ValidDeviceID("d:1") || ValidHostID("h:1") {
		t.Fatal("colon routing alphabet mismatch")
	}
}

func TestOpaqueIdentifiersKeepChannelPunctuation(t *testing.T) {
	for _, value := range []string{"req-1", "req/1", "req+1", "req#1", "req*1", "req@=+~!#$%&'()*,-.;:/?[]^_{}", strings.Repeat("r", 128)} {
		if !ValidOpaqueID(value, MaxOpaqueIDBytes) {
			t.Fatalf("valid opaque ID rejected: %q", value)
		}
	}
	for _, value := range []string{"", "req|1", "req id", "req\tid", "req\nid", "req\x00id", "req\x7fid", "café", strings.Repeat("r", 129)} {
		if ValidOpaqueID(value, MaxOpaqueIDBytes) {
			t.Fatalf("invalid opaque ID accepted: %q", value)
		}
	}
	if !ValidOpaqueField("", MaxOpaqueIDBytes) || ValidOpaqueID("", MaxOpaqueIDBytes) {
		t.Fatal("opaque field empty handling mismatch")
	}
	for _, value := range []string{"op/1", "op id", ".."} {
		if ValidOpaqueIDPath(value, MaxOpaqueIDBytes) {
			t.Fatalf("path-unsafe opaque ID accepted: %q", value)
		}
	}
	if !ValidOpaqueIDPath("op@1", MaxOpaqueIDBytes) {
		t.Fatal("valid path opaque ID rejected")
	}
}

func TestSessionIdentifiersStayOpaqueUTF8(t *testing.T) {
	for _, value := range []string{"session@1", "session~1", "sess/ü", strings.Repeat("s", 512)} {
		if !ValidSessionID(value) {
			t.Fatalf("valid session ID rejected: %q", value)
		}
	}
	for _, value := range []string{"", "session|1", "sess\n1", string([]byte{0xff}), strings.Repeat("s", 513)} {
		if ValidSessionID(value) {
			t.Fatalf("invalid session ID accepted: %q", value)
		}
	}
	if !ValidSessionIDPath("sessü") || ValidSessionIDPath("a/b") || ValidSessionIDPath("..") {
		t.Fatal("session path validation mismatch")
	}
}

func TestValidGrantID(t *testing.T) {
	for _, value := range []string{"grant-1", "g_1.2:3-AZ", strings.Repeat("g", MaxGrantIDBytes)} {
		if !ValidGrantID(value) {
			t.Fatalf("valid grant ID rejected: %q", value)
		}
	}
	for _, value := range []string{"", "grant/1", "grant@1", "grant|1", "grant 1", strings.Repeat("g", MaxGrantIDBytes+1)} {
		if ValidGrantID(value) {
			t.Fatalf("invalid grant ID accepted: %q", value)
		}
	}
}
