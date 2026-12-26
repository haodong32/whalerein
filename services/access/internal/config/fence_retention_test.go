package config

import (
	"strings"
	"testing"
)

// Zero selects the documented 30-day fence default, and cleanup substitutes the
// same default. Validation must compare that effective value with
// storage.retention: a zero fence_retention with a longer object retention would
// let the age sweep delete a fence while a referenced object is still live.
func TestParseRejectsUnsafeDefaultFenceRetention(t *testing.T) {
	unsafe := strings.Replace(minimalYAML,
		"storage:\n  backend: access-http",
		"storage:\n  backend: access-http\n  retention: 1000h\n  fence_retention: 0", 1)
	if _, err := Parse([]byte(unsafe), env(validEnv())); err == nil || !strings.Contains(err.Error(), "fence_retention must exceed") {
		t.Fatalf("unsafe zero fence_retention accepted: err=%v", err)
	}
	safe := strings.Replace(unsafe, "fence_retention: 0", "fence_retention: 1100h", 1)
	if _, err := Parse([]byte(safe), env(validEnv())); err != nil {
		t.Fatalf("explicit fence_retention longer than retention refused: %v", err)
	}
}
