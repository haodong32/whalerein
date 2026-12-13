package main

import (
	"context"
	"errors"
	"net"
	"net/http"
	"net/netip"
	"strconv"
	"time"

	"github.com/prometheus/procfs"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
)

type nodeTelemetry struct {
	Version                string
	WSConnections          uint32
	CPUPercent, MemPercent float64
}

func metricsAddress(value string) (string, error) {
	if value == "" {
		return "", nil
	}
	// Docker Compose forwards a host loopback port (for example 127.0.0.1:9083)
	// to the container's dedicated read-only /metrics listener on 0.0.0.0:9080.
	if value == "0.0.0.0:9080" {
		return value, nil
	}
	host, port, err := net.SplitHostPort(value)
	address, addrErr := netip.ParseAddr(host)
	number, portErr := strconv.ParseUint(port, 10, 16)
	if err != nil || addrErr != nil || !address.IsLoopback() || portErr != nil || number == 0 {
		return "", errors.New("WHALEREIN_INTERNAL_ADDR must be a loopback address with a valid port or 0.0.0.0:9080")
	}
	return value, nil
}

// machineLoad samples Linux host counters on successive node reports. A
// platform without procfs can still report transport and Host load.
type machineLoad struct {
	fs       procfs.FS
	enabled  bool
	previous procfs.CPUStat
}

func newMachineLoad() *machineLoad {
	fs, err := procfs.NewDefaultFS()
	return &machineLoad{fs: fs, enabled: err == nil}
}

func (m *machineLoad) sample() (cpu, memory float64) {
	if !m.enabled {
		return 0, 0
	}
	if stat, err := m.fs.Stat(); err == nil {
		cpu = cpuUsage(m.previous, stat.CPUTotal)
		m.previous = stat.CPUTotal
	}
	if mem, err := m.fs.Meminfo(); err == nil && mem.MemTotal != nil && mem.MemAvailable != nil {
		memory = percentUsed(float64(*mem.MemAvailable), float64(*mem.MemTotal))
	}
	return cpu, memory
}

func cpuUsage(previous, current procfs.CPUStat) float64 {
	sum := func(stat procfs.CPUStat) float64 {
		return stat.User + stat.Nice + stat.System + stat.Idle + stat.Iowait + stat.IRQ + stat.SoftIRQ + stat.Steal
	}
	before := sum(previous)
	if before == 0 {
		return 0
	}
	return percentUsed(current.Idle+current.Iowait-previous.Idle-previous.Iowait, sum(current)-before)
}

func percentUsed(available, total float64) float64 {
	if total <= 0 || available < 0 || available > total {
		return 0
	}
	return 100 * (total - available) / total
}

func openMetricsListener(address string, metrics http.Handler) (*http.Server, net.Listener, error) {
	if address == "" {
		return nil, nil, nil
	}
	listener, err := net.Listen("tcp", address)
	if err != nil {
		return nil, nil, err
	}
	mux := http.NewServeMux()
	mux.Handle("GET /metrics", metrics)
	return &http.Server{Handler: mux, ReadHeaderTimeout: 5 * time.Second, WriteTimeout: 10 * time.Second}, listener, nil
}

func nodeSnapshot(readiness *diagnostics.Readiness, counts func() (hosts, connections int), load *machineLoad, version string) func(context.Context) (bool, uint32, nodeTelemetry) {
	return func(ctx context.Context) (bool, uint32, nodeTelemetry) {
		checkCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
		defer cancel()
		healthy := len(readiness.Check(checkCtx)) == 0
		hosts, connections := counts()
		cpu, memory := load.sample()
		return healthy, uint32(hosts), nodeTelemetry{
			Version: version, WSConnections: uint32(connections), CPUPercent: cpu, MemPercent: memory,
		}
	}
}
