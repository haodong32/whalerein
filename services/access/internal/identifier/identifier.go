// Package identifier holds the one identifier contract shared by the Access
// HTTP, pairing, request-lane and WebSocket transports.
//
// Two alphabets are intentional:
//
//   - Opaque identifiers (request, command, channel, trace, operation, proof)
//     travel in bodies, headers, paths or frame correlation fields. They are
//     bounded printable ASCII without the canonical "|" AAD separator.
//   - Routing identifiers (host_id, device_id) are embedded in WebSocket
//     channel names as "/"-delimited segments, in HTTP URL path segments and,
//     for host_id, in the Host bearer credential "host:<host_id>:<password>".
//     They must therefore exclude the channel delimiters "/", "#", "+", "*",
//     the path-unsafe segments "." and "..", the backslash path separator, and,
//     for host_id, ":". Printable path punctuation such as "?", "%", "&", ";",
//     "@", "=", "~", "!", "," and internal dots ("host.example") remains valid
//     and is percent-encoded at HTTP path boundaries. A host or device id
//     accepted at creation must always be routable.
package identifier

import (
	"strings"
	"unicode"
	"unicode/utf8"
)

// Shared identifier bounds from proto/v1/WIRE.md.
const (
	MaxHostIDBytes    = 200
	MaxDeviceIDBytes  = 200
	MaxOpaqueIDBytes  = 128
	MaxChannelIDBytes = 128
	MaxGrantIDBytes   = 128
	MaxSessionIDBytes = 512
)

// ValidGrantID reports whether value is a non-empty Host-owned grant
// identifier accepted by both pairing and HTTP revocation routes.
func ValidGrantID(value string) bool {
	if value == "" || len(value) > MaxGrantIDBytes {
		return false
	}
	for index := 0; index < len(value); index++ {
		c := value[index]
		if (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
			c == '_' || c == '.' || c == ':' || c == '-' {
			continue
		}
		return false
	}
	return true
}

// PathSafe reports whether a value can be placed in one URL path segment
// without changing the matched route or addressing a traversal segment.
func PathSafe(value string) bool {
	if value == "." || value == ".." {
		return false
	}
	return !strings.ContainsAny(value, `/\`)
}

// ValidHostID reports whether value is a bounded host identifier that can be
// used as a WebSocket channel segment, a URL path segment and the Host bearer
// identity.
func ValidHostID(value string) bool {
	return validRoutingSegment(value, MaxHostIDBytes, false) && PathSafe(value)
}

// ValidHostIDPath is retained for callers that name path safety explicitly.
// ValidHostID now already requires it.
func ValidHostIDPath(value string) bool {
	return ValidHostID(value)
}

// ValidDeviceID reports whether value is a bounded device identifier that can
// be used as a WebSocket channel segment and a URL path segment. A device id is
// not part of the Host bearer credential, so ":" remains available.
func ValidDeviceID(value string) bool {
	return validRoutingSegment(value, MaxDeviceIDBytes, true) && PathSafe(value)
}

// ValidDeviceIDPath is retained for callers that name path safety explicitly.
// ValidDeviceID now already requires it.
func ValidDeviceIDPath(value string) bool {
	return ValidDeviceID(value)
}

// validRoutingSegment enforces printable ASCII (0x21-0x7e), the length bound
// and the channel-delimiter exclusion shared by host and device identifiers.
// allowColon is false for host ids because "host:<host_id>:<credential>" splits
// on the first two colons.
func validRoutingSegment(value string, maxBytes int, allowColon bool) bool {
	if value == "" || len(value) > maxBytes {
		return false
	}
	for index := 0; index < len(value); index++ {
		character := value[index]
		if character < 0x21 || character > 0x7e {
			return false
		}
		switch character {
		case '|', '/', '#', '+', '*':
			return false
		case ':':
			if !allowColon {
				return false
			}
		}
	}
	return true
}

// ValidOpaqueID reports whether value is a non-empty opaque identifier within
// maxBytes: printable ASCII (0x21-0x7e) without "|". Request ids, command ids,
// channel ids and correlation values use this alphabet and may contain the
// channel delimiters "/", "#", "+" and "*".
func ValidOpaqueID(value string, maxBytes int) bool {
	return value != "" && ValidOpaqueField(value, maxBytes)
}

// ValidOpaqueField is ValidOpaqueID where an absent value is allowed (for
// example an empty command_id or trace_id).
func ValidOpaqueField(value string, maxBytes int) bool {
	if len(value) > maxBytes {
		return false
	}
	for index := 0; index < len(value); index++ {
		character := value[index]
		if character < 0x21 || character > 0x7e || character == '|' {
			return false
		}
	}
	return true
}

// ValidOpaqueIDPath is ValidOpaqueID plus URL path-segment safety.
func ValidOpaqueIDPath(value string, maxBytes int) bool {
	return ValidOpaqueID(value, maxBytes) && PathSafe(value)
}

// ValidSessionID reports whether value is a non-empty UTF-8 identifier bounded
// in encoded bytes without control characters or the canonical "|" separator.
func ValidSessionID(value string) bool {
	if value == "" || len(value) > MaxSessionIDBytes || !utf8.ValidString(value) {
		return false
	}
	for _, character := range value {
		if character == '|' || unicode.IsControl(character) {
			return false
		}
	}
	return true
}

// ValidSessionIDPath is ValidSessionID plus URL path-segment safety.
func ValidSessionIDPath(value string) bool {
	return ValidSessionID(value) && PathSafe(value)
}
