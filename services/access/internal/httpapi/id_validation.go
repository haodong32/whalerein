package httpapi

import (
	"github.com/whalerein/whalerein/services/access/internal/identifier"
)

// The routing and opaque identifier validators delegate to the one shared
// contract in internal/identifier. Host and Device ids are embedded in
// WebSocket channel segments and HTTP path segments, so they exclude the
// channel delimiters ("/", "#", "+", "*"), the canonical "|" separator, exact
// "."/".." segments and "\"; Host ids additionally exclude ":" because the
// Host bearer credential is "host:<host_id>:<password>".
func validHostID(value string) bool        { return identifier.ValidHostID(value) }
func validHostIDPath(value string) bool    { return identifier.ValidHostIDPath(value) }
func validDeviceID(value string) bool      { return identifier.ValidDeviceID(value) }
func validDeviceIDPath(value string) bool  { return identifier.ValidDeviceIDPath(value) }
func validSessionID(value string) bool     { return identifier.ValidSessionID(value) }
func validSessionIDPath(value string) bool { return identifier.ValidSessionIDPath(value) }

// validOpaqueID/validOpaqueIDPath and validChannelID cover identifiers that
// travel in bodies, headers or path segments but never in a WebSocket channel
// name (operation ids, channel_id fields). They keep the opaque printable-ASCII
// alphabet, including "/", "#", "+" and "*".
func validOpaqueID(value string) bool {
	return identifier.ValidOpaqueID(value, identifier.MaxOpaqueIDBytes)
}
func validOpaqueIDPath(value string) bool {
	return identifier.ValidOpaqueIDPath(value, identifier.MaxOpaqueIDBytes)
}
func validChannelID(value string) bool {
	return identifier.ValidOpaqueID(value, identifier.MaxChannelIDBytes)
}

func validGrantID(value string) bool { return identifier.ValidGrantID(value) }
