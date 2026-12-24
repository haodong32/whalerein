package standalone

import (
	"net/http"
	"strings"
	"testing"
)

// decodeAdminJSON documents that it "rejects a malformed one". A body with a
// second JSON document (or trailing garbage) after the request object is not a
// single well-formed admin request: silently applying the first document hides
// the malformed input from scripted admin clients. The decoder must consume
// the whole body and refuse any trailing value.
func TestAdminJSONBodyMustBeOneDocument(t *testing.T) {
	fixture := newAdminFixture(t)
	for _, tc := range []struct {
		name string
		body string
	}{
		{"second document", `{"maxUses":1}{"maxUses":2}`},
		{"trailing garbage", `{"maxUses":1} trailing`},
		{"second document after newline", "{\"maxUses\":1}\n{\"maxUses\":2}"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			recorder := adminRequest(t, fixture.handler, http.MethodPost,
				"/v1/standalone/host-enrollment-tokens", "admin-token", []byte(tc.body))
			if recorder.Code != http.StatusBadRequest {
				t.Fatalf("status = %d body=%s, want 400 for a malformed admin body", recorder.Code, recorder.Body.String())
			}
			if !strings.Contains(recorder.Body.String(), `"error":"invalid_request"`) {
				t.Fatalf("body = %s, want invalid_request", recorder.Body.String())
			}
		})
	}
	// A single document with surrounding whitespace stays accepted.
	recorder := adminRequest(t, fixture.handler, http.MethodPost,
		"/v1/standalone/host-enrollment-tokens", "admin-token", []byte("{\"maxUses\":1}\n\t "))
	if recorder.Code != http.StatusOK {
		t.Fatalf("valid body status = %d body=%s", recorder.Code, recorder.Body.String())
	}
}
