package meter

// MeterKind identifies one metered connection principal.
const (
	KindHost   = "host"
	KindDevice = "device"
)

// Sample is one cumulative counter reading for one connection reference.
//
// The transport reports cumulative in/out byte counters per connection
// reference. The meter computes deltas and attributes the reference to a
// workspace; a new connection starts a new reference at sequence 1, and every
// later drain of that connection (including its final closed reading) carries
// the next sequence. Closed marks the final reading of a connection that has
// gone away; its baseline is released once that reading is applied.
type Sample struct {
	Kind      string
	HostID    string
	DeviceID  string
	ConnID    uint64
	Epoch     string
	InBytes   uint64
	OutBytes  uint64
	ConnSeq   uint64
	Reference string
	Closed    bool
}
