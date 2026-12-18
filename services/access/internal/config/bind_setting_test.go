package config

import (
	"strings"
	"testing"
)

// TestParseRejectsRetiredBindSetting pins why operator documentation must not
// tell deployments to disable a plaintext listener with `bind = 0`: Access has
// no bind setting, and strict decoding rejects the field before serving.
func TestParseRejectsRetiredBindSetting(t *testing.T) {
	raw := strings.Replace(minimalYAML, "listen:", "bind: 0\nlisten:", 1)
	_, err := Parse([]byte(raw), env(validEnv()))
	if err == nil {
		t.Fatal("Parse accepted the retired bind setting")
	}
	if !strings.Contains(err.Error(), "field bind not found") {
		t.Fatalf("Parse error = %v, want the strict unknown-field error", err)
	}
}
