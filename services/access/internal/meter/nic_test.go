package meter

import (
	"os"
	"path/filepath"
	"testing"
)

const netDevFixture = `Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 111 1 0 0 0 0 0 0 222 1 0 0 0 0 0 0
  eth0: 123456 10 0 0 0 0 0 0 987654 20 0 0 0 0 0 0
  eth1: 1 1 0 0 0 0 0 0 2 1 0 0 0 0 0 0
`

func TestParseNetDevReadsTheConfiguredInterface(t *testing.T) {
	tx, rx, ok := ParseNetDev([]byte(netDevFixture), "eth0")
	if !ok || tx != 987654 || rx != 123456 {
		t.Fatalf("eth0 = tx %d rx %d ok %v", tx, rx, ok)
	}
	tx, rx, ok = ParseNetDev([]byte(netDevFixture), "eth1")
	if !ok || tx != 2 || rx != 1 {
		t.Fatalf("eth1 = tx %d rx %d ok %v", tx, rx, ok)
	}
}

func TestParseNetDevRejectsUnknownOrMalformedEntries(t *testing.T) {
	cases := []struct {
		name  string
		raw   string
		iface string
	}{
		{"unknown interface", netDevFixture, "eth9"},
		{"empty interface", netDevFixture, " "},
		{"incomplete counters", "eth0: 1 2 3\n", "eth0"},
		{"non-numeric receive", "eth0: x 1 0 0 0 0 0 0 2 1 0 0 0 0 0 0\n", "eth0"},
		{"non-numeric transmit", "eth0: 1 1 0 0 0 0 0 0 x 1 0 0 0 0 0 0\n", "eth0"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if _, _, ok := ParseNetDev([]byte(tc.raw), tc.iface); ok {
				t.Fatal("malformed entry accepted")
			}
		})
	}
}

func TestNICReaderReadsInjectedProcFixtures(t *testing.T) {
	dir := t.TempDir()
	netDev := filepath.Join(dir, "dev")
	bootID := filepath.Join(dir, "boot_id")
	if err := os.WriteFile(netDev, []byte(netDevFixture), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(bootID, []byte("boot-1234\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	reader := &NICReader{interfaceName: "eth0", netDevPath: netDev, bootIDPath: bootID}
	counters := reader.Read()
	if counters.BootID != "boot-1234" || counters.TxBytes != 987654 || counters.RxBytes != 123456 {
		t.Fatalf("counters = %+v", counters)
	}
}

func TestNICReaderReturnsZeroValuesOnMissingFiles(t *testing.T) {
	reader := &NICReader{
		interfaceName: "eth0",
		netDevPath:    filepath.Join(t.TempDir(), "missing-dev"),
		bootIDPath:    filepath.Join(t.TempDir(), "missing-boot"),
	}
	counters := reader.Read()
	if counters != (NICCounters{}) {
		t.Fatalf("counters = %+v", counters)
	}
	var nilReader *NICReader
	if nilReader.Read() != (NICCounters{}) {
		t.Fatal("nil reader returned counters")
	}
}

func TestNewNICReaderUsesDefaultProcPaths(t *testing.T) {
	reader := NewNICReader("eth0")
	if reader.netDevPath != DefaultNetDevPath || reader.bootIDPath != DefaultBootIDPath || reader.interfaceName != "eth0" {
		t.Fatalf("reader = %+v", reader)
	}
	// Reading the real /proc hierarchy must never panic; on non-Linux hosts it
	// returns the documented zero values.
	_ = reader.Read()
}
