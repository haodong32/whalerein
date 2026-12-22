// Package selfstatus owns the bounded HTTPS bootstrap relay used by a Device
// that lost the last ordinary grant's receipt.
//
// The exchange is a service-only lane: an unauthenticated HTTPS submission is
// admitted only for the exact SELF_STATUS purpose, relayed to one Host on a
// private service channel, and answered by that Host. Access never answers a
// status itself, never persists a row and never creates ordinary relay
// admission. A Host reply is accepted only for the exact one-shot tuple that
// created the waiter; every other reply is indistinguishable from an
// inaccessible tuple and leaves the caller pending.
package selfstatus

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"regexp"
	"sync"
	"time"

	whalereinv1 "github.com/whalerein/whalerein/proto/v1/bindings/go"
	"github.com/whalerein/whalerein/services/access/internal/config"
	"github.com/whalerein/whalerein/services/access/internal/diagnostics"
	"github.com/whalerein/whalerein/services/access/internal/identifier"
	"github.com/whalerein/whalerein/services/access/internal/ws"
	"google.golang.org/protobuf/proto"
)

// Frame and admission bounds. Every value is a hard ceiling; a deployment may
// lower a limit through Config but cannot raise it past these constants.
const (
	// MaxFrameBytes bounds the serialized SelfStatusRequest body.
	MaxFrameBytes = 12*1024 + 512
	// MaxRequestBytes bounds the HTTPS envelope that carries the frame.
	MaxRequestBytes = 20 * 1024
	// MinChallengeBytes and MaxChallengeBytes bound the fresh client challenge.
	MinChallengeBytes = 16
	MaxChallengeBytes = 64
	// MaxGrantIDBytes bounds the claimed grant identity.
	MaxGrantIDBytes = 128
	// ExchangeTimeout bounds one full HTTPS -> WebSocket -> Host exchange.
	ExchangeTimeout = 5 * time.Second
	// ReplayTTL is how long a used challenge stays unusable.
	ReplayTTL = 10 * time.Minute
	// MaxInflight bounds concurrent waiters across the node.
	MaxInflight = 256
	// MaxInflightPerHost bounds concurrent waiters for one Host.
	MaxInflightPerHost = 32
	// MaxInflightPerCaller bounds concurrent waiters for one caller.
	MaxInflightPerCaller = 8
	// MaxChallenges bounds the in-memory replay tombstones.
	MaxChallenges = 4096
	// MaxChallengesPerCaller caps each caller's distinct exchanges per replay window.
	MaxChallengesPerCaller = 32
)

// Typed refusals. None of them carries a peer identity, channel or frame byte, so
// a log line or HTTP error cannot disclose the claimed tuple.
var (
	// ErrInvalid is a malformed frame, identifier or oversize body.
	ErrInvalid = errors.New("self-status: invalid request")
	// ErrInaccessible is the single answer for an unknown Host and for a Host
	// that refused the tuple. The two are deliberately indistinguishable.
	ErrInaccessible = errors.New("self-status: tuple inaccessible")
	// ErrHostOffline is a known Host with no current connection.
	ErrHostOffline = errors.New("self-status: host offline")
	// ErrHostUnavailable is an unreconciled presence view, a publish failure or
	// a Host reply that does not prove any status.
	ErrHostUnavailable = errors.New("self-status: host unavailable")
	// ErrTimeout is an exchange whose bounded wait elapsed without a reply.
	ErrTimeout = errors.New("self-status: reply timeout")
	// ErrBusy is a per-node, per-Host or per-caller admission refusal.
	ErrBusy = errors.New("self-status: admission limit reached")
	// ErrReplay is a challenge that was already submitted inside ReplayTTL.
	ErrReplay = errors.New("self-status: challenge already used")
)

// grantIDPattern matches the Host-owned grant identity accepted by pairing.
var grantIDPattern = regexp.MustCompile(`^[A-Za-z0-9_.:-]{1,128}$`)

// Host and Device ids use the shared routing alphabet in internal/identifier:
// printable ASCII up to 200 bytes, excluding the channel delimiters
// ("/", "#", "+", "*"), the canonical "|" separator and (for Host ids) ":".

// Presence is the WebSocket-derived Host directory. known=false means Access has
// no reconciled view, never that the Host is online.
type Presence interface {
	HostPresence(hostID string) (online, known bool)
}

// Publisher publishes one complete transport message.
type Publisher interface {
	PublishMessage(ctx context.Context, message ws.ServerMessage) error
}

// Input is one bounded HTTPS self-status submission.
type Input struct {
	DeviceID       string
	HandshakeFrame []byte
	Finish         bool
	// HostID is the pinned opaque Host route from the request path.
	HostID string
	// GrantID is the claimed Host-issued grant identity.
	GrantID string
	// Challenge is the fresh random value the Host must echo.
	Challenge []byte
	// Caller is an in-memory admission key. It is never persisted or logged.
	Caller string
	// TraceID is the bounded HTTP diagnostic correlation id.
	TraceID string
}

// Config bounds the relay. Zero values take the package ceilings.
type Config struct {
	ExchangeTimeout      time.Duration
	ReplayTTL            time.Duration
	MaxInflight          int
	MaxInflightPerHost   int
	MaxInflightPerCaller int
	MaxChallenges        int
	MaxFrameBytes        int
	Now                  func() time.Time
	Random               io.Reader
}

// Dependencies wires the self-status relay.
type Dependencies struct {
	Presence  Presence
	Publisher Publisher
	Config    Config
	Metrics   *diagnostics.Metrics
	Logger    *slog.Logger
}

type replayKey struct {
	finish    bool
	host      string
	grant     string
	challenge [32]byte
}

type waiter struct {
	finish    bool
	requestID string
	hostID    string
	grantID   string
	challenge []byte
	caller    string
	deadline  time.Time
	completed bool
	result    chan outcome
}

type challengeRecord struct {
	caller string
	until  time.Time
}

type outcome struct {
	status *whalereinv1.SelfStatus
	err    error
}

// Service owns the transient self-status waiters. It holds no durable state;
// an Access restart drops every waiter and the caller retries (pending).
type Service struct {
	presence  Presence
	publisher Publisher
	cfg       Config
	metrics   *diagnostics.Metrics
	logger    *slog.Logger
	random    io.Reader

	mu             sync.Mutex
	waiters        map[string]*waiter
	inflight       int
	byHost         map[string]int
	byCaller       map[string]int
	challenges     map[replayKey]challengeRecord
	replayByCaller map[string]int
}

// New builds the bounded self-status relay.
func New(deps Dependencies) (*Service, error) {
	if deps.Presence == nil || deps.Publisher == nil {
		return nil, errors.New("selfstatus: presence and publisher are required")
	}
	cfg := deps.Config
	if cfg.ExchangeTimeout <= 0 {
		cfg.ExchangeTimeout = ExchangeTimeout
	}
	if cfg.ReplayTTL <= 0 {
		cfg.ReplayTTL = ReplayTTL
	}
	if cfg.MaxInflight <= 0 {
		cfg.MaxInflight = MaxInflight
	}
	if cfg.MaxInflightPerHost <= 0 {
		cfg.MaxInflightPerHost = MaxInflightPerHost
	}
	if cfg.MaxInflightPerCaller <= 0 {
		cfg.MaxInflightPerCaller = MaxInflightPerCaller
	}
	if cfg.MaxChallenges <= 0 {
		cfg.MaxChallenges = MaxChallenges
	}
	if cfg.MaxFrameBytes <= 0 {
		cfg.MaxFrameBytes = MaxFrameBytes
	}
	if cfg.Now == nil {
		cfg.Now = func() time.Time { return time.Now().UTC() }
	}
	if cfg.Random == nil {
		cfg.Random = rand.Reader
	}
	if deps.Metrics == nil {
		deps.Metrics = diagnostics.NewMetrics()
	}
	if deps.Logger == nil {
		deps.Logger = slog.Default()
	}
	return &Service{
		presence:       deps.Presence,
		publisher:      deps.Publisher,
		cfg:            cfg,
		metrics:        deps.Metrics,
		logger:         deps.Logger,
		random:         cfg.Random,
		waiters:        map[string]*waiter{},
		byHost:         map[string]int{},
		byCaller:       map[string]int{},
		challenges:     map[replayKey]challengeRecord{},
		replayByCaller: map[string]int{},
	}, nil
}

// MaxFrameSize reports the configured frame ceiling.
func (s *Service) MaxFrameSize() int { return s.cfg.MaxFrameBytes }

// ValidateFrame enforces the exact status-frame contract on a decoded
// SelfStatusRequest: a bounded opaque grant claim and a fresh challenge.
func ValidateFrame(grantID string, challenge []byte) error {
	if !grantIDPattern.MatchString(grantID) {
		return fmt.Errorf("%w: grant id", ErrInvalid)
	}
	if len(challenge) < MinChallengeBytes || len(challenge) > MaxChallengeBytes {
		return fmt.Errorf("%w: challenge length", ErrInvalid)
	}
	return nil
}

// Submit relays one bounded status frame and waits for the exact Host reply.
// It never synthesizes a status: only a matching Host reply yields a value.
func (s *Service) Submit(ctx context.Context, input Input) (*whalereinv1.SelfStatus, error) {
	started := s.cfg.Now()
	if !identifier.ValidHostID(input.HostID) {
		return nil, fmt.Errorf("%w: host id", ErrInvalid)
	}
	if err := ValidateExchange(input.GrantID, input.Challenge, input.DeviceID, input.HandshakeFrame, input.Finish); err != nil {
		return nil, err
	}
	challenge := append([]byte(nil), input.Challenge...)

	now := s.cfg.Now()
	s.mu.Lock()
	s.pruneLocked(now)
	key := replayKey{host: input.HostID, grant: input.GrantID, challenge: sha256.Sum256(challenge), finish: input.Finish}
	if _, used := s.challenges[key]; used {
		s.mu.Unlock()
		s.observe("self_status_submit", started, "replay")
		return nil, ErrReplay
	}
	caller := input.Caller
	if caller == "" {
		caller = "unknown"
	}
	if s.inflight >= s.cfg.MaxInflight ||
		s.byHost[input.HostID] >= s.cfg.MaxInflightPerHost ||
		s.byCaller[caller] >= s.cfg.MaxInflightPerCaller ||
		len(s.challenges) >= s.cfg.MaxChallenges || s.replayByCaller[caller] >= MaxChallengesPerCaller {
		s.mu.Unlock()
		s.observe("self_status_submit", started, "busy")
		return nil, ErrBusy
	}
	requestID, err := s.newRequestIDLocked()
	if err != nil {
		s.mu.Unlock()
		s.logger.Warn("self-status request id unavailable")
		return nil, ErrHostUnavailable
	}
	w := &waiter{
		finish:    input.Finish,
		requestID: requestID,
		hostID:    input.HostID,
		grantID:   input.GrantID,
		challenge: challenge,
		caller:    caller,
		deadline:  now.Add(s.cfg.ExchangeTimeout),
		result:    make(chan outcome, 1),
	}
	s.waiters[requestID] = w
	s.inflight++
	s.byHost[input.HostID]++
	s.byCaller[caller]++
	s.challenges[key] = challengeRecord{caller: caller, until: now.Add(s.cfg.ReplayTTL)}
	s.replayByCaller[caller]++
	s.mu.Unlock()
	defer s.removeWaiter(w)

	// Reserve the same caller, Host and replay budget for every exchange before
	// consulting presence. Negative answers take the same bounded time;
	// only a matching Host reply discloses an accessible tuple.
	exchangeCtx, cancel := context.WithTimeout(ctx, s.cfg.ExchangeTimeout)
	defer cancel()
	unavailable := func(err error) (*whalereinv1.SelfStatus, error) {
		<-exchangeCtx.Done()
		s.observe("self_status_submit", started, outcomeName(err))
		return nil, err
	}
	online, known := s.presence.HostPresence(input.HostID)
	if !known {
		s.releaseChallenge(key, caller)
		return unavailable(ErrHostUnavailable)
	}
	if !online {
		s.releaseChallenge(key, caller)
		return unavailable(ErrHostOffline)
	}

	request := &whalereinv1.HostRequest{
		RequestId:       requestID,
		HostId:          input.HostID,
		Kind:            whalereinv1.RequestKind_REQUEST_KIND_SELF_STATUS,
		ExpiresAtUnixMs: w.deadline.UnixMilli(),
		ProtocolVersion: config.MinSupportedProtocolVersion,
		RelayVersion:    ws.RelayEpoch,
		Body:            marshalExchange(input, challenge),
	}
	if len(input.TraceID) > 0 && len(input.TraceID) <= 64 {
		request.TraceId = input.TraceID
	}
	payload, err := proto.Marshal(request)
	if err != nil || len(payload) > s.cfg.MaxFrameBytes+256 {
		s.releaseChallenge(key, caller)
		return nil, ErrInvalid
	}
	if err := s.publisher.PublishMessage(exchangeCtx, ws.ServerMessage{
		Channel:     ws.SelfStatusRequestChannel(input.HostID),
		Body:        payload,
		Correlation: requestID,
		Deadline:    w.deadline,
	}); err != nil {
		// A publish error can follow WebSocket acceptance. Retain this challenge
		// for the replay window and let the caller start a fresh exchange.
		s.logger.Warn("self-status publish failed", "error", err.Error())
		return unavailable(ErrHostUnavailable)
	}

	select {
	case <-exchangeCtx.Done():
		if ctx.Err() != nil {
			return unavailable(ErrHostUnavailable)
		}
		return unavailable(ErrTimeout)
	case result := <-w.result:
		if result.err != nil {
			return unavailable(result.err)
		}
		s.observe("self_status_submit", started, "ok")
		return result.status, nil
	}
}

// Complete resolves one Host reply for the exact waiter tuple. It returns true
// only when this reply settled the exchange; a foreign, stale or malformed
// reply returns false and the waiter stays pending until its deadline.
func (s *Service) Complete(_ context.Context, channelHost string, result *whalereinv1.HostResult) bool {
	if result == nil || result.GetRequestId() == "" {
		return false
	}
	if result.GetHostId() != "" && result.GetHostId() != channelHost {
		return false
	}
	s.mu.Lock()
	w := s.waiters[result.GetRequestId()]
	if w == nil || w.completed || w.hostID != channelHost || !s.cfg.Now().Before(w.deadline) {
		s.mu.Unlock()
		return false
	}
	var resolved outcome
	switch result.GetStatus() {
	case whalereinv1.OnlineStatus_rejected:
		// The Host refused to disclose any status for this tuple. Access maps
		// it to the same answer an unknown Host produces.
		resolved.err = ErrInaccessible
	case whalereinv1.OnlineStatus_succeeded:
		status, ok := matchStatus(w, result.GetResultBody())
		if !ok {
			// A reply that does not bind the exact claim and challenge is not
			// this exchange's answer; leave the waiter for a genuine reply or
			// the bounded timeout.
			s.mu.Unlock()
			return false
		}
		resolved.status = status
	default:
		resolved.err = ErrHostUnavailable
	}
	w.completed = true
	w.result <- resolved
	s.mu.Unlock()
	return true
}

// matchStatus validates that a succeeded reply carries exactly this waiter's
// grant claim and challenge. It deliberately does not inspect the grant state:
// the wire contract leaves the sealed Host-to-Device payload opaque, and the
// outer envelope's revocation fields are not Access authority.
func matchStatus(w *waiter, body []byte) (*whalereinv1.SelfStatus, bool) {
	if len(body) == 0 || len(body) > MaxFrameBytes {
		return nil, false
	}
	var status whalereinv1.SelfStatus
	if err := proto.Unmarshal(body, &status); err != nil {
		return nil, false
	}
	if status.GetGrantId() != w.grantID || status.GetFinish() != w.finish ||
		len(status.GetHandshakeFrame()) == 0 {
		return nil, false
	}
	if len(status.GetChallenge()) != len(w.challenge) ||
		subtle.ConstantTimeCompare(status.GetChallenge(), w.challenge) != 1 {
		return nil, false
	}
	return &status, true
}

func (s *Service) removeWaiter(w *waiter) {
	s.mu.Lock()
	if s.waiters[w.requestID] == w {
		delete(s.waiters, w.requestID)
		s.releaseLocked(w)
	}
	s.mu.Unlock()
}

// releaseChallenge makes one reserved replay challenge usable again after a
// refusal that provably did not publish the exchange to the Host (offline or
// unreconciled presence, or a frame that could not be encoded). A challenge
// that may have reached the Host stays consumed; retrying it is a replay.
func (s *Service) releaseChallenge(key replayKey, caller string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	record, ok := s.challenges[key]
	if !ok || record.caller != caller {
		return
	}
	delete(s.challenges, key)
	if s.replayByCaller[caller] > 1 {
		s.replayByCaller[caller]--
	} else {
		delete(s.replayByCaller, caller)
	}
}

func (s *Service) releaseLocked(w *waiter) {
	if s.inflight > 0 {
		s.inflight--
	}
	if s.byHost[w.hostID] > 1 {
		s.byHost[w.hostID]--
	} else {
		delete(s.byHost, w.hostID)
	}
	if s.byCaller[w.caller] > 1 {
		s.byCaller[w.caller]--
	} else {
		delete(s.byCaller, w.caller)
	}
}

// pruneLocked drops expired challenges. New exchanges are refused at the
// ceiling so an unexpired replay record always stays in force.
func (s *Service) pruneLocked(now time.Time) {
	for key, record := range s.challenges {
		if !now.Before(record.until) {
			delete(s.challenges, key)
			s.replayByCaller[record.caller]--
			if s.replayByCaller[record.caller] == 0 {
				delete(s.replayByCaller, record.caller)
			}
		}
	}
}

// newRequestIDLocked returns a fresh opaque correlation id. A random collision
// is retried; the map is under the caller's lock.
func (s *Service) newRequestIDLocked() (string, error) {
	for attempt := 0; attempt < 4; attempt++ {
		raw := make([]byte, 16)
		if _, err := io.ReadFull(s.random, raw); err != nil {
			return "", err
		}
		id := hex.EncodeToString(raw)
		if _, exists := s.waiters[id]; !exists {
			return id, nil
		}
	}
	return "", errors.New("selfstatus: request id collision")
}

func marshalExchange(input Input, challenge []byte) []byte {
	body, err := proto.Marshal(&whalereinv1.SelfStatusRequest{
		GrantId: input.GrantID, Challenge: challenge, DeviceId: input.DeviceID,
		HandshakeFrame: input.HandshakeFrame, Finish: input.Finish,
	})
	if err != nil {
		return nil
	}
	return body
}

// ValidateExchange limits the two opaque SIGMA-I relay steps.
func ValidateExchange(grantID string, challenge []byte, deviceID string, frame []byte, finish bool) error {
	if err := ValidateFrame(grantID, challenge); err != nil {
		return err
	}
	minimum, maximum := 1216, 4*1024
	if finish {
		minimum, maximum = 5373, 12*1024
	}
	if !identifier.ValidDeviceID(deviceID) || len(frame) < minimum || len(frame) > maximum {
		return ErrInvalid
	}
	return nil
}

func (s *Service) observe(stage string, started time.Time, outcome string) {
	if s.metrics != nil {
		s.metrics.ObserveAccessStage(stage, s.cfg.Now().Sub(started), outcome)
	}
}

func outcomeName(err error) string {
	switch {
	case errors.Is(err, ErrInaccessible):
		return "inaccessible"
	case errors.Is(err, ErrHostOffline):
		return "offline"
	case errors.Is(err, ErrHostUnavailable):
		return "unavailable"
	case errors.Is(err, ErrTimeout):
		return "timeout"
	case errors.Is(err, ErrBusy):
		return "busy"
	case errors.Is(err, ErrReplay):
		return "replay"
	default:
		return "invalid"
	}
}
