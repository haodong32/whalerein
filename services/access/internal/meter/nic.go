package meter

import (
	"os"
	"strconv"
	"strings"
)

// Default host NIC counter locations. Access normally runs natively, where
// these describe the provider-billed interface; a container namespace reports
// its own counters and the scope tells Cloud not to use them for cost.
const (
	DefaultNetDevPath = "/proc/net/dev"
	DefaultBootIDPath = "/proc/sys/kernel/random/boot_id"
)

// NICCounters is one cumulative host NIC reading for the process boot.
type NICCounters struct {
	BootID  string
	TxBytes uint64
	RxBytes uint64
}

// NICReader reads the cumulative tx/rx byte counters for one interface. All
// failures (missing /proc, unknown interface, unreadable boot id) yield zero
// or empty values so non-Linux hosts and restricted containers keep reporting
// health instead of failing startup or the sync loop.
type NICReader struct {
	interfaceName string
	netDevPath    string
	bootIDPath    string
}

// NewNICReader builds a reader for the configured interface.
func NewNICReader(interfaceName string) *NICReader {
	return &NICReader{
		interfaceName: interfaceName,
		netDevPath:    DefaultNetDevPath,
		bootIDPath:    DefaultBootIDPath,
	}
}

// Read returns the current boot id and cumulative counters. It never returns
// an error.
func (r *NICReader) Read() NICCounters {
	if r == nil {
		return NICCounters{}
	}
	counters := NICCounters{BootID: readBootID(r.bootIDPath)}
	raw, err := os.ReadFile(r.netDevPath)
	if err != nil {
		return counters
	}
	tx, rx, ok := ParseNetDev(raw, r.interfaceName)
	if !ok {
		return counters
	}
	counters.TxBytes = tx
	counters.RxBytes = rx
	return counters
}

// ParseNetDev parses one /proc/net/dev document for the named interface and
// returns the cumulative transmit and receive byte counts.
func ParseNetDev(raw []byte, interfaceName string) (tx, rx uint64, ok bool) {
	if strings.TrimSpace(interfaceName) == "" {
		return 0, 0, false
	}
	for _, line := range strings.Split(string(raw), "\n") {
		name, counters, found := strings.Cut(line, ":")
		if !found || strings.TrimSpace(name) != interfaceName {
			continue
		}
		fields := strings.Fields(counters)
		// Receive bytes are field 0 and transmit bytes are field 8 after the
		// colon; both sides must be complete to avoid a partial reading.
		if len(fields) < 9 {
			return 0, 0, false
		}
		received, err := strconv.ParseUint(fields[0], 10, 64)
		if err != nil {
			return 0, 0, false
		}
		transmitted, err := strconv.ParseUint(fields[8], 10, 64)
		if err != nil {
			return 0, 0, false
		}
		return transmitted, received, true
	}
	return 0, 0, false
}

func readBootID(path string) string {
	raw, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(raw))
}
