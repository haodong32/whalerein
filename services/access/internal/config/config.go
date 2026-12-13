// Package config loads and validates the WhaleRein Access configuration.
//
// Secrets are always read from environment variables through ${NAME}
// substitution. Configuration values are never logged; callers can use
// Redacted for a safe startup summary.
package config

import (
	"bytes"
	"crypto/ed25519"
	"crypto/x509"
	"encoding/base64"
	"errors"
	"fmt"
	"math"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/clientaddr"
	"gopkg.in/yaml.v3"
)

// Duration is a YAML duration such as "10m" or "500ms".
type Duration time.Duration

// UnmarshalYAML implements yaml.Unmarshaler.
func (d *Duration) UnmarshalYAML(value *yaml.Node) error {
	if value.Kind != yaml.ScalarNode {
		return fmt.Errorf("duration must be a string")
	}
	parsed, err := time.ParseDuration(value.Value)
	if err != nil {
		return fmt.Errorf("invalid duration %q", value.Value)
	}
	*d = Duration(parsed)
	return nil
}

// MarshalYAML implements yaml.Marshaler.
func (d Duration) MarshalYAML() (any, error) { return time.Duration(d).String(), nil }

// D returns the standard library duration.
func (d Duration) D() time.Duration { return time.Duration(d) }

// Config is the complete Access configuration.
type Config struct {
	Mode string `yaml:"mode"`
	// Drain keeps the process serving established routes but asks the next
	// sync hello to advertise the incarnation as draining, so Central stops
	// placing new Hosts on it.
	Drain                 bool             `yaml:"drain"`
	Listen                string           `yaml:"listen"`
	InternalListen        string           `yaml:"internal_listen"`
	PublicURL             string           `yaml:"public_url"`
	DatabasePath          string           `yaml:"database_path"`
	AdminToken            string           `yaml:"admin_token"`
	HostProvisioningToken string           `yaml:"host_provisioning_token"`
	Broker                BrokerConfig     `yaml:"broker"`
	WS                    WSConfig         `yaml:"ws"`
	Line                  LineConfig       `yaml:"line"`
	Admission             AdmissionConfig  `yaml:"admission"`
	Internal              InternalConfig   `yaml:"internal"`
	HTTP                  HTTPConfig       `yaml:"http"`
	External              ExternalConfig   `yaml:"external"`
	Pairing               PairingConfig    `yaml:"pairing"`
	Requests              RequestConfig    `yaml:"requests"`
	Revocation            RevocationConfig `yaml:"revocation"`
	Presence              PresenceConfig   `yaml:"presence"`
	Cleanup               CleanupConfig    `yaml:"cleanup"`
	Storage               StorageConfig    `yaml:"storage"`
	Transport             TransportConfig  `yaml:"transport"`
	Protocol              ProtocolConfig   `yaml:"protocol"`
	Log                   LogConfig        `yaml:"log"`
}

// ExternalConfig describes external account mode.
//
// External mode is explicit: an operator selects the trusted account service
// and its issuer keys, and Access never falls back to Standalone or to an
// unconfigured authority.
type ExternalConfig struct {
	RequireDeviceSession     bool   `yaml:"require_device_session"`
	SessionEnvironment       string `yaml:"session_environment"`
	SessionAuthorityRevision string `yaml:"session_authority_revision"`

	ServiceIdentity  string                    `yaml:"service_identity"`
	Issuer           string                    `yaml:"issuer"`
	Region           string                    `yaml:"region"`
	MQTTURL          string                    `yaml:"mqtt_url"`
	ClockSkew        Duration                  `yaml:"clock_skew"`
	VerificationKeys []ExternalVerificationKey `yaml:"verification_keys"`

	// Central node directory. All four values are configured together: a
	// managed node reports its health and current incarnation to exactly one
	// account service. Standalone mode leaves them empty.
	ControlURL   string `yaml:"control_url"`
	NodeID       string `yaml:"node_id"`
	NodeToken    string `yaml:"node_token"`
	Incarnation  string `yaml:"incarnation"`
	NodeCapacity int    `yaml:"node_capacity"`

	// Sync configures the durable node sync channel. It is enabled by default
	// when a control URL and node token are configured.
	Sync ExternalSyncConfig `yaml:"sync"`

	// Meter configures usage metering in External account mode. It is enabled
	// by default there; Standalone mode has no workspace to attribute usage to.
	Meter ExternalMeterConfig `yaml:"meter"`
}

// ExternalMeterConfig configures broker usage ingestion, report cadence and
// object admission bounds.
//
// ReportInterval is the initial usage report cadence in External mode; Cloud
// hints may tighten it while a served workspace is near its quota. NICScope is
// host when Access runs natively and container when its namespace cannot see
// the provider-billed interface; Cloud ignores container counters for cost.
// MaxInflightObjects bounds concurrent object reservations per workspace; the
// reservation cap applies in both object backends so a caller cannot pin an
// unbounded number of transfers. Zero selects DefaultMeterMaxInflightObjects
// for a Config built directly from Go.
type ExternalMeterConfig struct {
	Enabled            bool     `yaml:"enabled"`
	ReportInterval     Duration `yaml:"report_interval"`
	NICInterface       string   `yaml:"nic_interface"`
	NICScope           string   `yaml:"nic_scope"`
	MaxInflightObjects int      `yaml:"max_inflight_objects"`
}

// ExternalSyncConfig bounds the node-initiated sync channel.
//
// Hold is the requested long-poll duration; Cloud may cap it with a hint, and
// the client halves it after repeated proxy timeouts. ReportInterval is the
// usage-report cadence that Cloud hints may tighten. RequestTimeout bounds one
// push request and the hold's response wait; PushTimeout bounds a push that
// must not park.
type ExternalSyncConfig struct {
	Enabled        bool     `yaml:"enabled"`
	Hold           Duration `yaml:"hold"`
	ReportInterval Duration `yaml:"report_interval"`
	RequestTimeout Duration `yaml:"request_timeout"`
	PushTimeout    Duration `yaml:"push_timeout"`
	// FreshWindow bounds how long a proven revocation cursor stays usable. A
	// node that cannot refresh it refuses new managed sessions.
	FreshWindow Duration `yaml:"fresh_window"`
}

// ExternalVerificationKey is one pinned issuer key with its validity window.
//
// The window bounds are RFC 3339 timestamps. An omitted bound means unbounded on
// that side: a key with neither bound is trusted for any issue time, which is
// what "pinned by the operator" already implies. Durations are not accepted
// because a bound is a wall-clock instant, and a duration from the epoch made an
// omitted not_after read as "ended in 1970".
type ExternalVerificationKey struct {
	ID        string    `yaml:"id"`
	PublicKey string    `yaml:"public_key"`
	NotBefore Timestamp `yaml:"not_before"`
	NotAfter  Timestamp `yaml:"not_after"`
}

// Timestamp is an RFC 3339 instant; the empty string means unbounded.
type Timestamp time.Time

// UnmarshalYAML implements yaml.Unmarshaler.
func (t *Timestamp) UnmarshalYAML(value *yaml.Node) error {
	if value.Kind != yaml.ScalarNode {
		return fmt.Errorf("timestamp must be a string")
	}
	trimmed := strings.TrimSpace(value.Value)
	if trimmed == "" {
		*t = Timestamp(time.Time{})
		return nil
	}
	parsed, err := time.Parse(time.RFC3339, trimmed)
	if err != nil {
		return fmt.Errorf("invalid timestamp %q: use RFC 3339, or leave it empty for unbounded", value.Value)
	}
	*t = Timestamp(parsed.UTC())
	return nil
}

// MarshalYAML implements yaml.Marshaler.
func (t Timestamp) MarshalYAML() (any, error) {
	instant := time.Time(t)
	if instant.IsZero() {
		return "", nil
	}
	return instant.UTC().Format(time.RFC3339), nil
}

// Time returns the instant, or the zero time when the bound is open.
func (t Timestamp) Time() time.Time { return time.Time(t) }

// BrokerConfig describes the MQTT 5 broker connection.
type BrokerConfig struct {
	URL                string   `yaml:"url"`
	PublicURL          string   `yaml:"public_url"`
	ClientID           string   `yaml:"client_id"`
	Username           string   `yaml:"username"`
	Password           string   `yaml:"password"`
	CAFile             string   `yaml:"ca_file"`
	ServerName         string   `yaml:"server_name"`
	InsecureSkipVerify bool     `yaml:"insecure_skip_verify"`
	ConnectTimeout     Duration `yaml:"connect_timeout"`
	PublishTimeout     Duration `yaml:"publish_timeout"`
	KeepAlive          Duration `yaml:"keep_alive"`
	ReconnectMin       Duration `yaml:"reconnect_min"`
	ReconnectMax       Duration `yaml:"reconnect_max"`
}

// WSConfig is the in-process WebSocket transport. It replaces the external
// broker: Access terminates TLS itself and authenticates every connection
// with the same signed permit the HTTPS API uses.
type WSConfig struct {
	Listen       string   `yaml:"listen"`
	TLSCert      string   `yaml:"tls_cert"`
	TLSKey       string   `yaml:"tls_key"`
	MaxFrame     int      `yaml:"max_frame"`
	PingInterval Duration `yaml:"ping_interval"`
	IdleTimeout  Duration `yaml:"idle_timeout"`
}

// LineConfig bounds Mosquitto policy reconciliation.
type LineConfig struct {
	PolicyTTL         Duration `yaml:"policy_ttl"`
	ReconcileInterval Duration `yaml:"reconcile_interval"`
	HeartbeatInterval Duration `yaml:"heartbeat_interval"`
	OperationTimeout  Duration `yaml:"operation_timeout"`
}

// AdmissionConfig bounds the local grant cache.
type AdmissionConfig struct {
	MaxEntries         int      `yaml:"max_entries"`
	TTL                Duration `yaml:"ttl"`
	LoadTimeout        Duration `yaml:"load_timeout"`
	MaxBackgroundLoads int      `yaml:"max_background_loads"`
}

// InternalConfig guards the broker callback endpoints.
type InternalConfig struct {
	CallbackToken string `yaml:"callback_token"`
}

// HTTPConfig holds public/internal HTTP server tunables.
type HTTPConfig struct {
	ReadHeaderTimeout Duration              `yaml:"read_header_timeout"`
	ReadTimeout       Duration              `yaml:"read_timeout"`
	WriteTimeout      Duration              `yaml:"write_timeout"`
	IdleTimeout       Duration              `yaml:"idle_timeout"`
	MaxBodyBytes      int64                 `yaml:"max_body_bytes"`
	ClientAddress     ClientAddressConfig   `yaml:"client_address"`
	ClientReference   ClientReferenceConfig `yaml:"client_reference"`
}

// ClientAddressConfig selects the trusted proxies allowed to set the dedicated
// client-address header. An empty list is a direct deployment.
type ClientAddressConfig struct {
	TrustedProxies []string `yaml:"trusted_proxies"`
}

// ClientReferenceConfig controls windowed pseudonyms in access records. The
// key is a secret read from the environment; it is never logged.
type ClientReferenceConfig struct {
	Key    string `yaml:"key"`
	Window string `yaml:"window"`
}

// PairingConfig holds one-time invitation and claim tunables.
type PairingConfig struct {
	InvitationTTL Duration `yaml:"invitation_ttl"`
	ClaimTimeout  Duration `yaml:"claim_timeout"`
	ClaimTTL      Duration `yaml:"claim_ttl"`
	MaxFailures   int      `yaml:"max_failures"`
}

// RequestConfig holds forwarding and retention tunables.
type RequestConfig struct {
	MaxTTL          Duration `yaml:"max_ttl"`
	ForwardInterval Duration `yaml:"forward_interval"`
	Lease           Duration `yaml:"lease"`
	RetryInterval   Duration `yaml:"retry_interval"`
	MaxAttempts     int      `yaml:"max_attempts"`
	BatchSize       int      `yaml:"batch_size"`
	// MaxResultBytes is the raw ciphertext cap retained for one encrypted
	// result. The HTTP body budget separately bounds the encoded response.
	MaxResultBytes int64 `yaml:"max_result_bytes"`
}

// RevocationConfig holds revocation acknowledgement wait time.
type RevocationConfig struct {
	AckTimeout Duration `yaml:"ack_timeout"`
}

// PresenceConfig controls how long broker presence is cached.
type PresenceConfig struct {
	CacheTTL Duration `yaml:"cache_ttl"`
}

// CleanupConfig controls periodic retention work.
type CleanupConfig struct {
	Interval              Duration `yaml:"interval"`
	PairingTokenRetention Duration `yaml:"pairing_token_retention"`
}

// StorageConfig selects the one object transport used by this deployment.
//
// Storage.Backend is required and fixed for the deployment: either
// "access-http" (Access streams ciphertext through its authorized HTTP route
// and uses a node-local quota directory) or "s3" (Access issues signed part
// uploads and download plans while SQLite remains authoritative). S3 settings
// are only read in s3 mode. Byte limits are ordered object <= host <= node and
// a minimum filesystem reserve is checked against actual free space before
// admission in access-http mode.
type StorageConfig struct {
	Backend               string   `yaml:"backend"`
	Enabled               bool     `yaml:"enabled"`
	RootDir               string   `yaml:"root_dir"`
	NodeID                string   `yaml:"node_id"`
	OwnerID               string   `yaml:"owner_id"`
	MaxObjectBytes        int64    `yaml:"max_object_bytes"`
	MaxHostBytes          int64    `yaml:"max_host_bytes"`
	MaxNodeBytes          int64    `yaml:"max_node_bytes"`
	MaxObjects            int      `yaml:"max_objects"`
	MaxActiveUploads      int      `yaml:"max_active_uploads"`
	FreeSpaceReserveBytes int64    `yaml:"free_space_reserve_bytes"`
	Retention             Duration `yaml:"retention"`
	CleanupInterval       Duration `yaml:"cleanup_interval"`
	CleanupBatch          int      `yaml:"cleanup_batch"`
	UploadTimeout         Duration `yaml:"upload_timeout"`
	ReadTimeout           Duration `yaml:"read_timeout"`
	// VerifyRatePerSecond and VerifyBurst bound authenticated verify calls per
	// Host. Zero selects the 20/s, burst 40 defaults; a negative rate disables
	// the bound. The values are never client-selectable.
	VerifyRatePerSecond float64 `yaml:"verify_rate_per_second"`
	VerifyBurst         int     `yaml:"verify_burst"`
	// FenceRatePerSecond and FenceBurst bound authenticated attachment-fence
	// calls per Host with the same token-bucket shape. Zero selects the 20/s,
	// burst 40 defaults; a negative rate disables the bound.
	FenceRatePerSecond float64 `yaml:"fence_rate_per_second"`
	FenceBurst         int     `yaml:"fence_burst"`
	// FenceRetention prunes fence rows that are no longer needed by a live
	// object. It must stay longer than Storage.Retention (objects expire after
	// that window); zero selects the 30 day default.
	FenceRetention Duration `yaml:"fence_retention"`
	// FenceMaxPerHost caps how many fence scopes one Host may retain. The
	// oldest scope is evicted first; zero selects the 4096 default.
	FenceMaxPerHost int      `yaml:"fence_max_per_host"`
	S3              S3Config `yaml:"s3"`
}

// S3Config holds the S3-compatible object provider settings. Credentials are
// secrets and are never included in Redacted.
type S3Config struct {
	Bucket          string   `yaml:"bucket"`
	Region          string   `yaml:"region"`
	Endpoint        string   `yaml:"endpoint"`
	ForcePathStyle  bool     `yaml:"force_path_style"`
	Prefix          string   `yaml:"prefix"`
	PresignTTL      Duration `yaml:"presign_ttl"`
	AccessKeyID     string   `yaml:"access_key_id"`
	SecretAccessKey string   `yaml:"secret_access_key"`
	SessionToken    string   `yaml:"session_token"`
}

// ProtocolConfig pins the supported wire protocol version.
type ProtocolConfig struct {
	Version uint32 `yaml:"version"`
}

// LogConfig configures structured logging.
type LogConfig struct {
	Level string `yaml:"level"`
}

var envPattern = regexp.MustCompile(`\$\{([A-Za-z_][A-Za-z0-9_]*)(:-([^}]*))?\}`)

// Supported wire protocol versions. A version outside this range would start
// Access successfully and then reject every real client, so configuration
// rejects it before any listener opens.
const (
	MinSupportedProtocolVersion = 1
	MaxSupportedProtocolVersion = 1
)

// Storage backends. One deployment uses exactly one backend for every object;
// there is no client selector and no runtime fallback.
const (
	StorageBackendAccessHTTP = "access-http"
	StorageBackendS3         = "s3"
)

// MaxS3PresignTTL bounds how long an issued part or read URL can stay valid.
const MaxS3PresignTTL = 7 * 24 * time.Hour

// Node sync channel defaults and bounds. The hold stays below common CDN
// origin idle timeouts; the bounds keep a misconfiguration from parking a node
// forever or from hammering Cloud.
const (
	DefaultSyncHold           = 20 * time.Second
	MaxSyncHold               = 60 * time.Second
	DefaultSyncReportInterval = 60 * time.Second
	DefaultSyncRequestTimeout = 10 * time.Second
	DefaultSyncPushTimeout    = 5 * time.Second
	DefaultSyncFreshWindow    = 60 * time.Second
	MaxSyncFreshWindow        = 5 * time.Minute
)

// Usage meter defaults and bounds. ReportInterval is the initial cadence; a
// Cloud hint may tighten or relax it inside the sync client's own bounds.
const (
	DefaultMeterReportInterval     = 60 * time.Second
	MinMeterReportInterval         = 10 * time.Second
	MaxMeterReportInterval         = 10 * time.Minute
	DefaultMeterNICInterface       = "eth0"
	DefaultMeterNICScopeHost       = "host"
	DefaultMeterNICScopeContainer  = "container"
	DefaultMeterMaxInflightObjects = 8
	MinMeterMaxInflightObjects     = 1
	MaxMeterMaxInflightObjects     = 1024
)

// Relay clock-skew budgets. A retention shorter than a transfer window plus a
// minute cannot distinguish a slow transfer from an expired object, and a
// retained object must outlive the whole Host signature acceptance window.
const (
	RelayClockSkewMargin = time.Minute
	RelaySignatureWindow = 3 * time.Minute
)

// tlsBrokerSchemes are the broker URL schemes that require TLS verification.
func tlsBrokerScheme(scheme string) bool {
	switch scheme {
	case "tls", "mqtts", "ssl":
		return true
	default:
		return false
	}
}

// loopbackHost reports whether a broker target is a local test endpoint.
func loopbackHost(host string) bool {
	if strings.EqualFold(host, "localhost") {
		return true
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// Default returns the baseline configuration used with a YAML overlay.
func Default() Config {
	return Config{
		Mode:           "standalone",
		Listen:         ":8080",
		InternalListen: "127.0.0.1:8081",
		Broker: BrokerConfig{
			ClientID:       "whalerein-access",
			Username:       "access",
			ConnectTimeout: Duration(10 * time.Second),
			PublishTimeout: Duration(5 * time.Second),
			KeepAlive:      Duration(30 * time.Second),
			ReconnectMin:   Duration(500 * time.Millisecond),
			ReconnectMax:   Duration(30 * time.Second),
		},
		WS: WSConfig{
			Listen:       "127.0.0.1:0",
			MaxFrame:     1 << 20,
			PingInterval: Duration(20 * time.Second),
			IdleTimeout:  Duration(60 * time.Second),
		},
		Line: LineConfig{
			PolicyTTL: Duration(30 * time.Second),
			// Reconcile must stay well inside the presence TTL: a snapshot is
			// the only repair for a lost disconnect event.
			ReconcileInterval: Duration(15 * time.Second),
			HeartbeatInterval: Duration(10 * time.Second),
			OperationTimeout:  Duration(5 * time.Second),
		},
		Admission: AdmissionConfig{
			MaxEntries:         10000,
			TTL:                Duration(5 * time.Minute),
			LoadTimeout:        Duration(250 * time.Millisecond),
			MaxBackgroundLoads: 64,
		},
		HTTP: HTTPConfig{
			ReadHeaderTimeout: Duration(5 * time.Second),
			ReadTimeout:       Duration(30 * time.Second),
			WriteTimeout:      Duration(30 * time.Second),
			IdleTimeout:       Duration(60 * time.Second),
			// Zero means "derive from the selected transport profile".
			MaxBodyBytes:    0,
			ClientReference: ClientReferenceConfig{Window: string(clientaddr.WindowMonthly)},
		},
		Pairing: PairingConfig{
			InvitationTTL: Duration(10 * time.Minute),
			ClaimTimeout:  Duration(15 * time.Second),
			ClaimTTL:      Duration(5 * time.Minute),
			MaxFailures:   5,
		},
		Requests: RequestConfig{
			MaxTTL:          Duration(24 * time.Hour),
			ForwardInterval: Duration(500 * time.Millisecond),
			Lease:           Duration(30 * time.Second),
			RetryInterval:   Duration(10 * time.Second),
			MaxAttempts:     5,
			BatchSize:       50,
			// Zero means "derive from the selected transport profile envelope".
			MaxResultBytes: 0,
		},
		Revocation: RevocationConfig{AckTimeout: Duration(10 * time.Second)},
		Presence:   PresenceConfig{CacheTTL: Duration(45 * time.Second)},
		Cleanup: CleanupConfig{
			Interval:              Duration(time.Minute),
			PairingTokenRetention: Duration(24 * time.Hour),
		},
		Storage: StorageConfig{
			// Backend is intentionally unset: an operator must choose exactly
			// one transport and an omitted value fails validation.
			RootDir:               "/var/lib/whalerein/payloads",
			NodeID:                "access",
			MaxObjectBytes:        16 << 20,
			MaxHostBytes:          256 << 20,
			MaxNodeBytes:          1 << 30,
			MaxObjects:            1024,
			MaxActiveUploads:      16,
			FreeSpaceReserveBytes: 1 << 30,
			Retention:             Duration(24 * time.Hour),
			CleanupInterval:       Duration(30 * time.Second),
			CleanupBatch:          100,
			UploadTimeout:         Duration(2 * time.Minute),
			ReadTimeout:           Duration(60 * time.Second),
			FenceRetention:        Duration(30 * 24 * time.Hour),
			FenceMaxPerHost:       4096,
			S3: S3Config{
				Prefix:     "whalerein-relay",
				PresignTTL: Duration(10 * time.Minute),
			},
		},
		Transport: TransportConfig{Profile: whalereinv1.DefaultTransportProfile},
		Protocol:  ProtocolConfig{Version: MinSupportedProtocolVersion},
		Log:       LogConfig{Level: "info"},
		External: ExternalConfig{
			Sync: ExternalSyncConfig{
				Enabled:        true,
				Hold:           Duration(DefaultSyncHold),
				ReportInterval: Duration(DefaultSyncReportInterval),
				RequestTimeout: Duration(DefaultSyncRequestTimeout),
				PushTimeout:    Duration(DefaultSyncPushTimeout),
				FreshWindow:    Duration(DefaultSyncFreshWindow),
			},
			Meter: ExternalMeterConfig{
				Enabled:            true,
				ReportInterval:     Duration(DefaultMeterReportInterval),
				NICInterface:       DefaultMeterNICInterface,
				NICScope:           DefaultMeterNICScopeHost,
				MaxInflightObjects: DefaultMeterMaxInflightObjects,
			},
		},
	}
}

// Load reads a YAML file, substitutes ${ENV} references, and validates it.
func Load(path string) (Config, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return Config{}, fmt.Errorf("read config: %w", err)
	}
	return Parse(raw, os.LookupEnv)
}

// LoadWithEnv is Load with an explicit environment lookup, for tests.
func LoadWithEnv(path string, lookup func(string) (string, bool)) (Config, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return Config{}, fmt.Errorf("read config: %w", err)
	}
	return Parse(raw, lookup)
}

// Parse expands environment references, decodes the YAML overlay, applies
// defaults and validates the result.
func Parse(raw []byte, lookup func(string) (string, bool)) (Config, error) {
	if lookup == nil {
		lookup = func(string) (string, bool) { return "", false }
	}
	expanded, err := expandEnv(raw, lookup)
	if err != nil {
		return Config{}, err
	}
	cfg := Default()
	decoder := yaml.NewDecoder(bytes.NewReader(expanded))
	decoder.KnownFields(true)
	if err := decoder.Decode(&cfg); err != nil {
		return Config{}, fmt.Errorf("decode config: %w", err)
	}
	effective, err := cfg.ResolveTransport()
	if err != nil {
		return Config{}, err
	}
	// Materialize derived bounds so every consumer sees the same numbers that
	// the resolved transport profile requires.
	cfg.Requests.MaxResultBytes = effective.ResultLimitBytes
	cfg.HTTP.MaxBodyBytes = effective.HTTPBodyBytes
	if err := cfg.Validate(); err != nil {
		return Config{}, err
	}
	return cfg, nil
}

func expandEnv(raw []byte, lookup func(string) (string, bool)) ([]byte, error) {
	// "$$" escapes a literal dollar sign.
	const placeholder = "\x00DOLLAR\x00"
	replaced := strings.ReplaceAll(string(raw), "$$", placeholder)
	var missing []string
	out := envPattern.ReplaceAllStringFunc(replaced, func(match string) string {
		groups := envPattern.FindStringSubmatch(match)
		name := groups[1]
		value, ok := lookup(name)
		if !ok {
			if groups[2] != "" {
				return groups[3]
			}
			missing = append(missing, name)
			return ""
		}
		return value
	})
	if len(missing) > 0 {
		return nil, fmt.Errorf("missing required environment variable(s): %s", strings.Join(missing, ", "))
	}
	return []byte(strings.ReplaceAll(out, placeholder, "$")), nil
}

// validateExternal checks the external account mode settings.
func (c Config) validateExternal() []string {
	var problems []string
	require := func(name, value string) {
		if strings.TrimSpace(value) == "" {
			problems = append(problems, name+" is required")
		}
	}
	require("external.service_identity", c.External.ServiceIdentity)
	require("external.issuer", c.External.Issuer)
	require("external.region", c.External.Region)
	if c.External.RequireDeviceSession {
		require("external.session_environment", c.External.SessionEnvironment)
		require("external.session_authority_revision", c.External.SessionAuthorityRevision)
	}
	require("external.mqtt_url", c.External.MQTTURL)
	controlSet := c.External.ControlURL != "" || c.External.NodeID != "" ||
		c.External.NodeToken != "" || c.External.Incarnation != ""
	if controlSet {
		require("external.control_url", c.External.ControlURL)
		require("external.node_id", c.External.NodeID)
		require("external.node_token", c.External.NodeToken)
		require("external.incarnation", c.External.Incarnation)
		if c.External.NodeCapacity < 0 {
			problems = append(problems, "external.node_capacity must not be negative")
		}
		if parsed, err := url.Parse(c.External.ControlURL); err != nil || parsed.Scheme == "" || parsed.Host == "" {
			problems = append(problems, "external.control_url must be an absolute URL")
		} else if parsed.Scheme != "https" && !loopbackHost(parsed.Hostname()) {
			problems = append(problems, "external.control_url must use HTTPS unless it is loopback")
		}
	}
	if len(c.External.VerificationKeys) == 0 {
		problems = append(problems, "external.verification_keys needs at least one key")
	}
	if identity, err := url.Parse(c.External.ServiceIdentity); err != nil || identity.Host == "" {
		problems = append(problems, "external.service_identity must be an absolute URL")
	}
	seen := map[string]bool{}
	for index, key := range c.External.VerificationKeys {
		label := fmt.Sprintf("external.verification_keys[%d]", index)
		if strings.TrimSpace(key.ID) == "" {
			problems = append(problems, label+".id is required")
		} else if seen[key.ID] {
			problems = append(problems, label+".id is duplicated")
		} else {
			seen[key.ID] = true
		}
		if material, err := base64.RawURLEncoding.DecodeString(key.PublicKey); err != nil {
			problems = append(problems, label+".public_key must be raw URL base64")
		} else if len(material) != ed25519.PublicKeySize {
			// Startup builds the trust store from the same decoded material, so
			// check-config must refuse a key the server would refuse rather than
			// report a preflight success and then crash-loop.
			problems = append(problems, fmt.Sprintf(
				"%s.public_key must decode to a %d-byte Ed25519 public key", label, ed25519.PublicKeySize))
		}
		if !key.NotBefore.Time().IsZero() && !key.NotAfter.Time().IsZero() &&
			!key.NotBefore.Time().Before(key.NotAfter.Time()) {
			problems = append(problems, label+".not_before must precede not_after")
		}
	}
	sync := c.External.Sync
	if sync.Hold == 0 && sync.ReportInterval == 0 && sync.RequestTimeout == 0 && sync.PushTimeout == 0 && sync.FreshWindow == 0 {
		// A Config built directly from Go rather than Parse may omit the whole
		// section. Treat it as the documented defaults instead of refusing an
		// otherwise complete configuration.
		sync = Default().External.Sync
	}
	if sync.Hold <= 0 {
		problems = append(problems, "external.sync.hold must be positive")
	} else if sync.Hold.D() > MaxSyncHold {
		problems = append(problems, "external.sync.hold must not exceed 60s")
	}
	if sync.ReportInterval <= 0 {
		problems = append(problems, "external.sync.report_interval must be positive")
	}
	if sync.RequestTimeout <= 0 {
		problems = append(problems, "external.sync.request_timeout must be positive")
	}
	if sync.PushTimeout <= 0 {
		problems = append(problems, "external.sync.push_timeout must be positive")
	}
	if sync.FreshWindow <= 0 {
		problems = append(problems, "external.sync.fresh_window must be positive")
	} else if sync.FreshWindow.D() > MaxSyncFreshWindow {
		problems = append(problems, "external.sync.fresh_window must not exceed 5m")
	}
	meter := c.External.Meter
	if meter == (ExternalMeterConfig{}) {
		// A Config built directly from Go may omit the whole section; use the
		// documented defaults rather than refusing a complete configuration.
		meter = Default().External.Meter
	}
	if meter.ReportInterval <= 0 {
		problems = append(problems, "external.meter.report_interval must be positive")
	} else if meter.ReportInterval.D() < MinMeterReportInterval {
		problems = append(problems, "external.meter.report_interval must be at least 10s")
	} else if meter.ReportInterval.D() > MaxMeterReportInterval {
		problems = append(problems, "external.meter.report_interval must not exceed 10m")
	}
	if meter.NICScope != DefaultMeterNICScopeHost && meter.NICScope != DefaultMeterNICScopeContainer {
		problems = append(problems, `external.meter.nic_scope must be "host" or "container"`)
	}
	if meter.Enabled && strings.TrimSpace(meter.NICInterface) == "" {
		problems = append(problems, "external.meter.nic_interface is required when metering is enabled")
	}
	switch {
	case meter.MaxInflightObjects == 0:
		// A Config built directly from Go may omit only this additive field.
		// Parsed YAML starts from the documented default, so this only keeps a
		// hand-built configuration valid.
	case meter.MaxInflightObjects < MinMeterMaxInflightObjects || meter.MaxInflightObjects > MaxMeterMaxInflightObjects:
		problems = append(problems, "external.meter.max_inflight_objects must be between 1 and 1024")
	}
	return problems
}

// Validate checks required values and bounded tunables without echoing
// secret values.
// validateWS enforces the transport contract: a configured listener always has
// bounded frame and keepalive settings, TLS is all-or-nothing, and a plaintext
// listener may only bind loopback.
func (c Config) validateWS() []string {
	var problems []string
	ws := c.WS
	if ws.Listen == "" {
		if ws.TLSCert != "" || ws.TLSKey != "" {
			problems = append(problems, "ws.tls_cert and ws.tls_key require ws.listen")
		}
		return problems
	}
	host, _, err := net.SplitHostPort(ws.Listen)
	if err != nil || host == "" {
		return append(problems, "ws.listen must be a host:port address")
	}
	if ws.MaxFrame <= 0 || ws.MaxFrame > 1<<20 {
		problems = append(problems, "ws.max_frame must be between 1 and 1048576 bytes")
	}
	if ws.PingInterval <= 0 {
		problems = append(problems, "ws.ping_interval must be positive")
	}
	if ws.IdleTimeout <= 0 || ws.IdleTimeout <= ws.PingInterval {
		problems = append(problems, "ws.idle_timeout must be positive and greater than ws.ping_interval")
	}
	if (ws.TLSCert == "") != (ws.TLSKey == "") {
		problems = append(problems, "ws.tls_cert and ws.tls_key must be configured together")
	}
	if ws.TLSCert == "" {
		ip := net.ParseIP(host)
		if host != "localhost" && (ip == nil || !ip.IsLoopback()) {
			problems = append(problems, "ws.listen is plaintext and must bind a loopback address")
		}
	}
	return problems
}

func (c Config) Validate() error {
	var problems []string
	switch c.Mode {
	case "standalone":
		// External mode owns these settings. Accepting one in Standalone but
		// ignoring it would silently drop an operator's enforcement request,
		// which matters most for the Device-session cutover.
		if len(c.External.VerificationKeys) > 0 || c.External.Issuer != "" || c.External.ControlURL != "" ||
			c.External.NodeID != "" || c.External.NodeToken != "" || c.External.Incarnation != "" ||
			c.External.RequireDeviceSession || c.External.SessionEnvironment != "" ||
			c.External.SessionAuthorityRevision != "" || c.External.ServiceIdentity != "" ||
			c.External.Region != "" || c.External.MQTTURL != "" || c.External.ClockSkew != 0 ||
			c.External.Sync != Default().External.Sync || c.External.Meter != Default().External.Meter {
			problems = append(problems, "external settings are only valid in external mode")
		}
	case "external":
		problems = append(problems, c.validateExternal()...)
	default:
		problems = append(problems, `mode must be "standalone" or "external"`)
	}
	require := func(name, value string) {
		if strings.TrimSpace(value) == "" {
			problems = append(problems, name+" is required")
		}
	}
	require("listen", c.Listen)
	require("internal_listen", c.InternalListen)
	if c.Listen == c.InternalListen {
		problems = append(problems, "internal_listen must differ from listen")
	}
	require("public_url", c.PublicURL)
	if c.PublicURL != "" {
		u, err := url.Parse(c.PublicURL)
		switch {
		case err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Host == "":
			problems = append(problems, "public_url must be an absolute http(s) URL")
		case u.User != nil:
			// This endpoint is copied into client-visible pairing URIs, so an
			// embedded credential would be disclosed. Use a dedicated secret
			// setting instead.
			problems = append(problems, "public_url must not embed credentials (userinfo)")
		}
	}
	require("database_path", c.DatabasePath)
	require("admin_token", c.AdminToken)
	require("host_provisioning_token", c.HostProvisioningToken)
	problems = append(problems, c.validateWS()...)
	require("broker.url", c.Broker.URL)
	if c.Broker.PublicURL != "" {
		u, err := url.Parse(c.Broker.PublicURL)
		switch {
		case err != nil || u.Host == "":
			problems = append(problems, "broker.public_url must be an absolute URL")
		case u.User != nil:
			// The advertised broker endpoint is copied into pairing URIs.
			problems = append(problems, "broker.public_url must not embed credentials (userinfo)")
		default:
			switch u.Scheme {
			case "mqtt", "mqtts", "tcp", "tls", "ssl":
			default:
				problems = append(problems, "broker.public_url must use mqtt, mqtts, tcp, tls or ssl")
			}
		}
	}
	if c.Broker.URL != "" {
		u, err := url.Parse(c.Broker.URL)
		if err != nil || u.Host == "" {
			// url.Parse returns a nil URL for several malformed inputs, so the
			// absolute-URL check must run before any field access.
			problems = append(problems, "broker.url must be an absolute URL")
		} else {
			switch u.Scheme {
			case "tcp", "tls", "mqtt", "mqtts", "ssl":
			default:
				problems = append(problems, "broker.url must use tcp, tls, mqtt, mqtts or ssl")
			}
			switch {
			case tlsBrokerScheme(u.Scheme):
				if c.Broker.InsecureSkipVerify {
					if !loopbackHost(u.Hostname()) {
						problems = append(problems, "broker.insecure_skip_verify is only allowed for a loopback broker; configure broker.ca_file for a remote TLS broker")
					}
					if c.Broker.CAFile != "" {
						problems = append(problems, "broker.ca_file has no effect while broker.insecure_skip_verify is true")
					}
				}
				if c.Broker.CAFile != "" {
					if err := validateCAFile(c.Broker.CAFile); err != nil {
						problems = append(problems, "broker.ca_file: "+err.Error())
					}
				}
			default:
				if c.Broker.CAFile != "" || c.Broker.ServerName != "" || c.Broker.InsecureSkipVerify {
					problems = append(problems, "broker.ca_file, broker.server_name and broker.insecure_skip_verify require a TLS broker.url")
				}
			}
		}
	}
	require("broker.username", c.Broker.Username)
	require("broker.password", c.Broker.Password)
	require("internal.callback_token", c.Internal.CallbackToken)
	if c.Internal.CallbackToken != "" && c.Internal.CallbackToken == c.AdminToken {
		problems = append(problems, "internal.callback_token must differ from admin_token")
	}
	effectiveTransport, transportErr := c.ResolveTransport()
	if transportErr != nil {
		problems = append(problems, transportErr.Error())
	} else if effectiveTransport.ResultLimitBytes <= 0 {
		problems = append(problems, "requests.max_result_bytes must be positive")
	}
	if c.Requests.MaxResultBytes < 0 {
		problems = append(problems, "requests.max_result_bytes must not be negative")
	}
	if c.HTTP.MaxBodyBytes < 0 {
		problems = append(problems, "http.max_body_bytes must not be negative")
	}
	if c.HTTP.ReadHeaderTimeout.D() <= 0 || c.HTTP.ReadTimeout.D() <= 0 ||
		c.HTTP.WriteTimeout.D() <= 0 || c.HTTP.IdleTimeout.D() <= 0 {
		problems = append(problems, "http timeouts must be positive")
	}
	if len(c.HTTP.ClientAddress.TrustedProxies) > 0 {
		if _, err := clientaddr.ParseTrustedProxies(c.HTTP.ClientAddress.TrustedProxies); err != nil {
			problems = append(problems, "http.client_address.trusted_proxies: "+err.Error())
		}
	}
	if _, err := clientaddr.ParseWindow(c.HTTP.ClientReference.Window); err != nil {
		problems = append(problems, "http.client_reference.window: "+err.Error())
	}
	if c.HTTP.ClientReference.Key != "" {
		if _, err := clientaddr.DecodeKey(c.HTTP.ClientReference.Key); err != nil {
			problems = append(problems, "http.client_reference.key: "+err.Error())
		}
	}
	if c.Line.PolicyTTL.D() <= 0 || c.Line.ReconcileInterval.D() <= 0 ||
		c.Line.HeartbeatInterval.D() <= 0 || c.Line.OperationTimeout.D() <= 0 {
		problems = append(problems, "line durations must be positive")
	}
	if c.Line.PolicyTTL.D() < time.Second || c.Line.PolicyTTL.D() > 120*time.Second {
		problems = append(problems, "line.policy_ttl must be between 1s and 120s")
	}
	if c.Line.HeartbeatInterval.D() >= c.Line.PolicyTTL.D() {
		problems = append(problems, "line.heartbeat_interval must be shorter than line.policy_ttl")
	}
	if c.Admission.MaxEntries <= 0 || c.Admission.TTL.D() <= 0 ||
		c.Admission.LoadTimeout.D() <= 0 || c.Admission.MaxBackgroundLoads <= 0 {
		problems = append(problems, "admission tunables must be positive")
	}
	if c.Pairing.InvitationTTL <= 0 || c.Pairing.ClaimTimeout <= 0 || c.Pairing.ClaimTTL <= 0 {
		problems = append(problems, "pairing durations must be positive")
	}
	if c.Pairing.MaxFailures <= 0 {
		problems = append(problems, "pairing.max_failures must be positive")
	}
	if c.Requests.MaxTTL <= 0 || c.Requests.ForwardInterval <= 0 || c.Requests.Lease <= 0 ||
		c.Requests.RetryInterval <= 0 || c.Requests.BatchSize <= 0 || c.Requests.MaxAttempts <= 0 {
		problems = append(problems, "requests tunables must be positive")
	}
	if c.Revocation.AckTimeout <= 0 {
		problems = append(problems, "revocation.ack_timeout must be positive")
	}
	if c.Presence.CacheTTL <= 0 {
		problems = append(problems, "presence.cache_ttl must be positive")
	} else {
		if c.Presence.CacheTTL.D() < c.Line.ReconcileInterval.D() {
			problems = append(problems, "presence.cache_ttl must be at least line.reconcile_interval")
		}
		if c.Line.HeartbeatInterval.D() >= c.Presence.CacheTTL.D() {
			problems = append(problems, "line.heartbeat_interval must be shorter than presence.cache_ttl")
		}
	}
	if c.Cleanup.Interval <= 0 || c.Cleanup.PairingTokenRetention <= 0 {
		problems = append(problems, "cleanup durations must be positive")
	}
	problems = append(problems, c.validateStorage()...)
	if c.Protocol.Version < MinSupportedProtocolVersion || c.Protocol.Version > MaxSupportedProtocolVersion {
		problems = append(problems, fmt.Sprintf(
			"protocol.version %d is unsupported; supported versions: %d-%d",
			c.Protocol.Version, MinSupportedProtocolVersion, MaxSupportedProtocolVersion))
	}
	switch c.Broker.ConnectTimeout.D() <= 0 || c.Broker.PublishTimeout.D() <= 0 || c.Broker.KeepAlive.D() <= 0 ||
		c.Broker.ReconnectMin.D() <= 0 || c.Broker.ReconnectMax.D() <= 0 {
	case true:
		problems = append(problems, "broker durations must be positive")
	}
	switch c.Log.Level {
	case "debug", "info", "warn", "error":
	default:
		problems = append(problems, "log.level must be debug, info, warn or error")
	}
	if len(problems) > 0 {
		return errors.New("invalid config: " + strings.Join(problems, "; "))
	}
	return nil
}

// validateStorage selects exactly one deployment-fixed object backend and
// checks only the settings that backend reads.
func (c Config) validateStorage() []string {
	problems := c.validateVerifyLimit()
	switch c.Storage.Backend {
	case StorageBackendAccessHTTP:
		return append(problems, c.validateHTTPStorage()...)
	case StorageBackendS3:
		return append(problems, c.validateS3Storage()...)
	case "":
		return append(problems, `storage.backend is required and must be "access-http" or "s3"`)
	default:
		return append(problems, `storage.backend must be exactly "access-http" or "s3"`)
	}
}

// validateVerifyLimit checks the Host budgets shared by both backends. A
// negative rate disables the corresponding bound; zero selects the defaults; a
// burst is only meaningful together with an enabled rate.
func (c Config) validateVerifyLimit() []string {
	var problems []string
	rate := c.Storage.VerifyRatePerSecond
	if math.IsNaN(rate) || math.IsInf(rate, 0) {
		problems = append(problems, "storage.verify_rate_per_second must be finite")
	}
	if c.Storage.VerifyBurst < 0 {
		problems = append(problems, "storage.verify_burst must not be negative")
	}
	fenceRate := c.Storage.FenceRatePerSecond
	if math.IsNaN(fenceRate) || math.IsInf(fenceRate, 0) {
		problems = append(problems, "storage.fence_rate_per_second must be finite")
	}
	if c.Storage.FenceBurst < 0 {
		problems = append(problems, "storage.fence_burst must not be negative")
	}
	if c.Storage.FenceMaxPerHost < 0 {
		problems = append(problems, "storage.fence_max_per_host must not be negative")
	}
	if c.Storage.FenceRetention < 0 {
		problems = append(problems, "storage.fence_retention must not be negative")
	}
	// TTL must outlive every object the fence could still reject. Zero selects
	// the 30 day default, which is longer than the default 24h retention.
	if fence := c.Storage.FenceRetention.D(); fence > 0 && fence <= c.Storage.Retention.D() {
		problems = append(problems, "storage.fence_retention must exceed storage.retention")
	}
	return problems
}

// validateHTTPStorage checks the temporary ciphertext quota settings and proves
// the root directory is writable before any listener opens. S3 settings are not
// read in this mode.
func (c Config) validateHTTPStorage() []string {
	if !c.Storage.Enabled {
		return nil
	}
	var problems []string
	add := func(condition bool, message string) {
		if condition {
			problems = append(problems, message)
		}
	}
	add(strings.TrimSpace(c.Storage.RootDir) == "" || !filepath.IsAbs(c.Storage.RootDir),
		"storage.root_dir must be an absolute path")
	add(strings.TrimSpace(c.Storage.NodeID) == "",
		"storage.node_id is required")
	add(c.Storage.MaxObjectBytes <= 0 || c.Storage.MaxHostBytes <= 0 || c.Storage.MaxNodeBytes <= 0,
		"storage byte limits must be positive")
	add(c.Storage.MaxHostBytes < c.Storage.MaxObjectBytes,
		"storage.max_host_bytes must be at least storage.max_object_bytes")
	add(c.Storage.MaxNodeBytes < c.Storage.MaxHostBytes,
		"storage.max_node_bytes must be at least storage.max_host_bytes")
	add(c.Storage.MaxObjects <= 0, "storage.max_objects must be positive")
	add(c.Storage.MaxActiveUploads <= 0 || c.Storage.MaxActiveUploads > c.Storage.MaxObjects,
		"storage.max_active_uploads must be positive and at most storage.max_objects")
	add(c.Storage.FreeSpaceReserveBytes <= 0,
		"storage.free_space_reserve_bytes must be positive")
	add(c.Storage.Retention <= 0, "storage.retention must be positive")
	add(c.Storage.CleanupInterval <= 0, "storage.cleanup_interval must be positive")
	add(c.Storage.CleanupBatch <= 0, "storage.cleanup_batch must be positive")
	add(c.Storage.UploadTimeout <= 0, "storage.upload_timeout must be positive")
	add(c.Storage.ReadTimeout <= 0, "storage.read_timeout must be positive")
	add(c.Storage.Retention.D() <= c.Storage.UploadTimeout.D()+RelayClockSkewMargin,
		"storage.retention must exceed storage.upload_timeout by at least the clock-skew margin")
	add(c.Storage.Retention.D() <= c.Storage.ReadTimeout.D()+RelayClockSkewMargin,
		"storage.retention must exceed storage.read_timeout by at least the clock-skew margin")
	add(c.Storage.Retention.D() <= RelaySignatureWindow+RelayClockSkewMargin,
		"storage.retention must exceed the Host signature window by at least the clock-skew margin")
	if len(problems) == 0 {
		if err := ensureStorageRoot(c.Storage.RootDir); err != nil {
			problems = append(problems, "storage.root_dir: "+err.Error())
		}
	}
	return problems
}

// validateS3Storage checks the provider settings used by the s3 backend. It
// deliberately does not require root_dir and never touches the filesystem, so
// an s3 deployment needs no payload volume.
func (c Config) validateS3Storage() []string {
	var problems []string
	add := func(condition bool, message string) {
		if condition {
			problems = append(problems, message)
		}
	}
	s3 := c.Storage.S3
	add(strings.TrimSpace(s3.Bucket) == "", "storage.s3.bucket is required")
	add(strings.TrimSpace(s3.Region) == "", "storage.s3.region is required")
	add(strings.TrimSpace(s3.AccessKeyID) == "", "storage.s3.access_key_id is required")
	add(strings.TrimSpace(s3.SecretAccessKey) == "", "storage.s3.secret_access_key is required")
	add(!safeObjectPrefix(s3.Prefix),
		`storage.s3.prefix must be printable, must not start with "/" and must not contain ".."`)
	add(s3.PresignTTL <= 0, "storage.s3.presign_ttl must be positive")
	add(s3.PresignTTL.D() > MaxS3PresignTTL, "storage.s3.presign_ttl must not exceed 7 days")
	add(c.Storage.UploadTimeout <= 0, "storage.upload_timeout must be positive")
	add(c.Storage.ReadTimeout <= 0, "storage.read_timeout must be positive")
	add(c.Storage.Retention <= 0, "storage.retention must be positive")
	add(c.Storage.Retention.D() <= c.Storage.UploadTimeout.D()+RelayClockSkewMargin,
		"storage.retention must exceed storage.upload_timeout by at least the clock-skew margin")
	add(c.Storage.Retention.D() <= c.Storage.ReadTimeout.D()+RelayClockSkewMargin,
		"storage.retention must exceed storage.read_timeout by at least the clock-skew margin")
	add(c.Storage.Retention.D() <= RelaySignatureWindow+RelayClockSkewMargin,
		"storage.retention must exceed the Host signature window by at least the clock-skew margin")
	add(s3.PresignTTL.D()+RelayClockSkewMargin > c.Storage.Retention.D(),
		"storage.s3.presign_ttl must leave a positive clock-skew budget below storage.retention")
	return problems
}

// safeObjectPrefix reports whether a configured S3 prefix is a safe,
// printable object-key prefix. An empty prefix addresses the bucket root.
func safeObjectPrefix(prefix string) bool {
	if strings.HasPrefix(prefix, "/") || strings.Contains(prefix, "..") {
		return false
	}
	for _, char := range prefix {
		if char < 0x20 || char > 0x7e {
			return false
		}
	}
	return true
}

// ensureStorageRoot creates the quota directory and proves it is writable with
// a short-lived probe file.
func ensureStorageRoot(root string) error {
	if err := os.MkdirAll(filepath.Join(root, "objects"), 0o750); err != nil {
		return errors.New("cannot be created")
	}
	if err := os.MkdirAll(filepath.Join(root, "tmp"), 0o750); err != nil {
		return errors.New("cannot be created")
	}
	file, err := os.CreateTemp(filepath.Join(root, "tmp"), ".config-probe-*")
	if err != nil {
		return errors.New("is not writable")
	}
	name := file.Name()
	_ = file.Close()
	_ = os.Remove(name)
	return nil
}

// validateCAFile reads the configured CA bundle at startup so a missing or
// non-PEM file fails check-config instead of the first TLS handshake.
func validateCAFile(path string) error {
	raw, err := os.ReadFile(path)
	if err != nil {
		return errors.New("cannot be read")
	}
	pool := x509.NewCertPool()
	if !pool.AppendCertsFromPEM(raw) {
		return errors.New("contains no PEM certificate")
	}
	return nil
}

// ResolveMQTTPublicURL returns the broker URL advertised in pairing URIs. When
// broker.public_url is omitted it is derived from public_url and the returned
// derived flag lets the caller warn about the fallback.
func (c Config) ResolveMQTTPublicURL() (string, bool) {
	if strings.TrimSpace(c.Broker.PublicURL) != "" {
		return strings.TrimRight(c.Broker.PublicURL, "/"), false
	}
	u, err := url.Parse(c.PublicURL)
	if err != nil || u.Hostname() == "" {
		return "", false
	}
	host := u.Hostname()
	port := u.Port()
	scheme := "mqtts"
	if u.Scheme == "http" {
		scheme = "mqtt"
	}
	if port == "" {
		if u.Scheme == "https" {
			port = "443"
		} else {
			port = "1883"
		}
	}
	return scheme + "://" + net.JoinHostPort(host, port), true
}

func sanitizeURL(raw string) string {
	parsed, err := url.Parse(raw)
	if err != nil || parsed.User == nil {
		return raw
	}
	parsed.User = nil
	return parsed.String()
}

// Redacted returns a log-safe summary. No token, password, secret or API key
// value is included.
func (c Config) Redacted() map[string]any {
	return map[string]any{
		"listen":                              c.Listen,
		"internal_listen":                     c.InternalListen,
		"mode":                                c.Mode,
		"public_url":                          sanitizeURL(c.PublicURL),
		"broker_url":                          sanitizeURL(c.Broker.URL),
		"broker_public_url":                   sanitizeURL(c.Broker.PublicURL),
		"broker_username":                     c.Broker.Username,
		"line_policy_ttl":                     c.Line.PolicyTTL.D().String(),
		"admission_entries":                   c.Admission.MaxEntries,
		"protocol_version":                    c.Protocol.Version,
		"log_level":                           c.Log.Level,
		"transport_profile":                   c.Transport.Profile,
		"client_address_trusted_proxies":      len(c.HTTP.ClientAddress.TrustedProxies),
		"client_reference_enabled":            strings.TrimSpace(c.HTTP.ClientReference.Key) != "",
		"client_reference_window":             c.HTTP.ClientReference.Window,
		"storage_enabled":                     c.Storage.Enabled,
		"storage_backend":                     c.Storage.Backend,
		"storage_root_configured":             c.Storage.RootDir != "",
		"storage_node_id":                     c.Storage.NodeID,
		"storage_max_object_bytes":            c.Storage.MaxObjectBytes,
		"storage_max_host_bytes":              c.Storage.MaxHostBytes,
		"storage_max_node_bytes":              c.Storage.MaxNodeBytes,
		"storage_max_objects":                 c.Storage.MaxObjects,
		"storage_max_active_uploads":          c.Storage.MaxActiveUploads,
		"storage_free_space_reserve":          c.Storage.FreeSpaceReserveBytes,
		"storage_retention":                   c.Storage.Retention.D().String(),
		"storage_fence_retention":             c.Storage.FenceRetention.D().String(),
		"storage_fence_max_per_host":          c.Storage.FenceMaxPerHost,
		"storage_s3_bucket":                   c.Storage.S3.Bucket,
		"storage_s3_region":                   c.Storage.S3.Region,
		"storage_s3_endpoint":                 c.Storage.S3.Endpoint,
		"storage_s3_prefix":                   c.Storage.S3.Prefix,
		"storage_s3_presign_ttl":              c.Storage.S3.PresignTTL.D().String(),
		"external_sync_enabled":               c.External.Sync.Enabled,
		"external_sync_hold":                  c.External.Sync.Hold.D().String(),
		"external_sync_report_interval":       c.External.Sync.ReportInterval.D().String(),
		"external_sync_request_timeout":       c.External.Sync.RequestTimeout.D().String(),
		"external_sync_push_timeout":          c.External.Sync.PushTimeout.D().String(),
		"external_meter_enabled":              c.External.Meter.Enabled,
		"external_meter_report_interval":      c.External.Meter.ReportInterval.D().String(),
		"external_meter_nic_interface":        c.External.Meter.NICInterface,
		"external_meter_nic_scope":            c.External.Meter.NICScope,
		"external_meter_max_inflight_objects": c.External.Meter.MaxInflightObjects,
	}
}
