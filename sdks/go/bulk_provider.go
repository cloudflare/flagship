package flagship

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"net/url"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

var (
	_ openfeature.FeatureProvider          = (*ClientProvider)(nil)
	_ openfeature.ContextAwareStateHandler = (*ClientProvider)(nil)
	_ openfeature.EventHandler             = (*ClientProvider)(nil)
)

// ChangeDetection selects how a ClientProvider learns about configuration changes.
type ChangeDetection string

const (
	// ChangeDetectionSSE connects to event streams the server advertises and
	// refreshes when notified. While there is no working stream, the provider
	// follows StreamFallback. Without credentials there is never a stream.
	ChangeDetectionSSE ChangeDetection = "sse"
	// ChangeDetectionPolling ignores event streams and refreshes every PollInterval.
	ChangeDetectionPolling ChangeDetection = "polling"
	// ChangeDetectionNone refreshes only on initialization and Identify.
	ChangeDetectionNone ChangeDetection = "none"
)

const (
	defaultClientTimeout    = 10 * time.Second
	defaultInactivityDelay  = 120 * time.Second
	hintCoalesceWindow      = 50 * time.Millisecond
	maxStreamReconnectDelay = 30 * time.Second
)

// hintRetryDelays is the backoff between refetches for one change event. A
// refetch that keeps failing transiently is retried at the last delay until it
// succeeds or a later event supersedes it.
var hintRetryDelays = []time.Duration{time.Second, 2 * time.Second, 4 * time.Second, 8 * time.Second, 16 * time.Second}

// streamReconnectBaseDelay is the first delay before reconnecting a stream.
var streamReconnectBaseDelay = 500 * time.Millisecond

// streamStableDuration is how long a stream must stay open, unless it delivers
// an event, before a later drop reconnects from the base delay again.
var streamStableDuration = 10 * time.Second

// ClientProviderOptions configures a ClientProvider.
//
// Provide one of AppID plus AccountID, Endpoint (ending in /evaluate), or
// OFREPBaseURL (any OFREP server, up to but not including /ofrep).
//
// The options also fix the provider's AccessMode. AppID plus AccountID with
// AuthToken, an Authorization entry in Headers, or a HeadersFactory is
// authenticated. AppID plus AccountID without any of those is public: requests
// go to the public endpoint, only flags marked public are visible, and changes
// are polled. Endpoint, OFREPBaseURL, or an HTTPClient without credentials is
// proxied: the URL is used as given and the provider behaves as authenticated.
// Public overrides all of these.
type ClientProviderOptions struct {
	AppID        string
	AccountID    string
	Endpoint     string
	BaseURL      string
	OFREPBaseURL string
	// Public selects public access explicitly. Set it when Endpoint or
	// OFREPBaseURL is a public URL, because the provider cannot tell one from a
	// proxy that adds credentials. The URL is used as given. No credentials are
	// sent, no event stream is requested, and a 401 means the app has no public
	// flags instead of being fatal. With AppID and AccountID the public routes
	// are used even if credentials are set.
	Public bool

	AuthToken      string
	Headers        http.Header
	HeadersFactory HeaderFactory
	HTTPClient     *http.Client
	// Timeout limits each request. Defaults to 10 seconds.
	Timeout        time.Duration
	Retries        int
	DisableRetries bool
	RetryDelay     time.Duration

	// ChangeDetection defaults to ChangeDetectionSSE.
	ChangeDetection ChangeDetection
	// PollInterval is the interval for ChangeDetectionPolling. Values below 5
	// seconds are raised to 5 seconds. Defaults to FallbackPollInterval. With
	// ChangeDetectionSSE it is used as FallbackPollInterval when that is unset,
	// and ignored otherwise.
	PollInterval time.Duration
	// StreamFallback selects what ChangeDetectionSSE does while there is no
	// working stream. Defaults to StreamFallbackPolling when
	// FallbackPollInterval or PollInterval is set, and to StreamFallbackNone
	// otherwise. Without credentials there is never a stream, so
	// StreamFallbackNone makes no background requests.
	StreamFallback StreamFallback
	// FallbackPollInterval is the polling interval while the stream fallback is
	// active. Defaults to 60 seconds, or 30 seconds without credentials. Values
	// below 5 seconds are raised to 5 seconds.
	FallbackPollInterval time.Duration
	// InactivityDelay overrides the server's inactivityDelaySec for Pause.
	InactivityDelay time.Duration

	Logging bool
	Logger  Logger
	Hooks   []openfeature.Hook
}

// ClientProvider is an OpenFeature provider for one static evaluation context,
// such as a single user. It follows the OFREP static-context provider
// guideline: initialization evaluates every flag with one bulk request, and
// evaluations read only that cache.
//
// The OpenFeature Go SDK does not notify providers when the evaluation context
// changes. Call Identify with the new context and keep the OpenFeature context
// in sync. An evaluation whose non-empty context differs from the provider's
// context returns INVALID_CONTEXT instead of another context's cached values.
type ClientProvider struct {
	client           *FlagshipClient
	hooks            []openfeature.Hook
	access           AccessMode
	changeDetection  ChangeDetection
	streamFallback   StreamFallback
	pollInterval     time.Duration
	fallbackInterval time.Duration
	pollWake         chan struct{}
	inactivity       time.Duration
	logging          bool
	logger           Logger
	events           chan openfeature.Event

	snapshot  atomic.Pointer[bulkSnapshot]
	refreshMu sync.Mutex

	// mu guards the lifecycle. A result is applied by checking the epoch and
	// storing the snapshot, the status and the events under one lock, so
	// Shutdown or Identify cannot fall between the check and the store.
	mu           sync.Mutex
	evalCtx      openfeature.EvaluationContext
	epoch        uint64
	cancel       context.CancelFunc
	wg           sync.WaitGroup
	session      *streamSession
	pauseTimer   *time.Timer
	blockedUntil time.Time
	// blockedStatus is the status (429 or 503) that set blockedUntil.
	blockedStatus int
	// stale is the state last reported to the application. It follows from
	// refreshFailed and streamLost.
	stale bool
	// refreshFailed is set from a failed refresh until one succeeds.
	refreshFailed bool
	// streamLost is set while a stream is down and nothing polls in its place.
	// Refreshing once does not end it, because later changes would go unseen.
	streamLost bool
	fatal      bool
	// status is what ChangeDetection reports.
	status ChangeDetectionStatus
	// fallbackReason is set while an SSE provider has no working stream.
	fallbackReason string
	// fallbackLogged records that the current outage has been logged. It
	// survives Identify, so one outage is logged once per provider.
	fallbackLogged bool
	// streamed records that a stream has connected at least once.
	streamed    bool
	proxyWarned bool
	// noPublicFlags is set while a public app answers 401.
	noPublicFlags bool
	// badContext is set once the server rejects the context with a 400.
	badContext bool
}

type bulkFlag struct {
	Key          string         `json:"key"`
	Value        any            `json:"value"`
	Variant      string         `json:"variant"`
	Reason       string         `json:"reason"`
	Metadata     map[string]any `json:"metadata"`
	ErrorCode    string         `json:"errorCode"`
	ErrorDetails string         `json:"errorDetails"`
}

type bulkEvaluation struct {
	flags map[string]bulkFlag
	raw   map[string]string
	// responseETag is the HTTP ETag, sent back as If-None-Match.
	responseETag string
	// configurationVersion is metadata.version, the applied configuration.
	configurationVersion string
	streams              []eventStreamDescriptor
}

type bulkSnapshot struct {
	contextKey string
	bulkEvaluation
}

type refreshKind int

const (
	refreshDiscover refreshKind = iota
	refreshHint
	refreshRevalidate
)

type bulkRequest struct {
	// ifNoneMatch is the ETag of the cached response.
	ifNoneMatch string
	// flagConfigEtag is the pending configuration version a change event
	// announced. It is not an HTTP ETag.
	flagConfigEtag         string
	flagConfigLastModified string
	requestEventStream     bool
}

// rateLimitError is a 429, or a 503 that carries Retry-After. Neither is
// retried at once; the provider waits for retryAfter when it is set.
type rateLimitError struct {
	status     int
	retryAfter time.Duration
	// deferred marks a request that was not sent because an earlier
	// Retry-After has not elapsed.
	deferred bool
}

func (e *rateLimitError) Error() string {
	if e.status == http.StatusServiceUnavailable {
		return "bulk evaluation is unavailable (HTTP 503)"
	}
	return "bulk evaluation was rate limited (HTTP 429)"
}

// staleMessage is the PROVIDER_STALE message for a response with Retry-After.
func (e *rateLimitError) staleMessage(access AccessMode) string {
	seconds := retryAfterSeconds(e.retryAfter)
	switch {
	case e.status != http.StatusServiceUnavailable:
		return fmt.Sprintf("Rate limited; retrying in %d s", seconds)
	case access == AccessPublic:
		return fmt.Sprintf("Public evaluation is disabled for this app; retrying in %d s", seconds)
	default:
		return fmt.Sprintf("Service unavailable; retrying in %d s", seconds)
	}
}

// NewClientProvider constructs an OFREP static-context provider.
func NewClientProvider(options ClientProviderOptions) (*ClientProvider, error) {
	changeDetection := options.ChangeDetection
	if changeDetection == "" {
		changeDetection = ChangeDetectionSSE
	}
	if changeDetection != ChangeDetectionSSE && changeDetection != ChangeDetectionPolling && changeDetection != ChangeDetectionNone {
		return nil, fmt.Errorf(`Flagship: ChangeDetection must be "sse", "polling", or "none"`)
	}
	if options.PollInterval < 0 {
		return nil, fmt.Errorf("Flagship: PollInterval must not be negative")
	}
	if options.FallbackPollInterval < 0 {
		return nil, fmt.Errorf("Flagship: FallbackPollInterval must not be negative")
	}
	streamFallback := options.StreamFallback
	if streamFallback == "" {
		// Polling is opt-in: setting an interval asks for it.
		streamFallback = StreamFallbackNone
		if options.FallbackPollInterval > 0 || options.PollInterval > 0 {
			streamFallback = StreamFallbackPolling
		}
	}
	if streamFallback != StreamFallbackPolling && streamFallback != StreamFallbackNone {
		return nil, fmt.Errorf(`Flagship: StreamFallback must be "polling" or "none"`)
	}
	endpoint := options.Endpoint
	if options.OFREPBaseURL != "" {
		if options.AppID != "" || endpoint != "" {
			return nil, fmt.Errorf(`Flagship: provide only one of "OFREPBaseURL", "AppID", or "Endpoint"`)
		}
		base, err := url.Parse(options.OFREPBaseURL)
		if err != nil || (base.Scheme != "https" && base.Scheme != "http") || base.Host == "" {
			return nil, fmt.Errorf("Flagship: OFREPBaseURL must be an absolute http or https URL: %s", options.OFREPBaseURL)
		}
		base.Path = strings.TrimRight(base.Path, "/") + "/evaluate"
		base.RawQuery, base.Fragment = "", ""
		endpoint = base.String()
	}
	timeout := options.Timeout
	if timeout == 0 {
		timeout = defaultClientTimeout
	}
	clientOptions := Options{
		AppID: options.AppID, AccountID: options.AccountID, Endpoint: endpoint, BaseURL: options.BaseURL,
		AuthToken: options.AuthToken, Headers: options.Headers, HeadersFactory: options.HeadersFactory,
		HTTPClient: options.HTTPClient, Timeout: timeout, Retries: options.Retries,
		DisableRetries: options.DisableRetries, RetryDelay: options.RetryDelay,
	}
	access := resolveAccess(clientOptions)
	if options.Public {
		access = AccessPublic
	}
	client, err := newClient(clientOptions, access)
	if err != nil {
		return nil, err
	}
	if _, err := client.bulkEndpoint(); err != nil {
		return nil, fmt.Errorf(`Flagship: the static-context provider requires an endpoint ending in "/evaluate"`)
	}
	logger := resolveLogger(options.Logger)
	debug := func(message string) {
		if options.Logging {
			logger.DebugContext(context.Background(), "Flagship: "+message)
		}
	}
	pollInterval := clampPollInterval(logger, "PollInterval", options.PollInterval)
	fallbackInterval := clampPollInterval(logger, "FallbackPollInterval", options.FallbackPollInterval)
	if fallbackInterval == 0 {
		switch {
		case changeDetection == ChangeDetectionSSE && pollInterval > 0:
			// Before FallbackPollInterval existed, PollInterval set this interval.
			fallbackInterval = pollInterval
			debug("PollInterval applies to ChangeDetectionPolling; using it as FallbackPollInterval")
		case access == AccessPublic:
			fallbackInterval = defaultPublicPollInterval
		default:
			fallbackInterval = defaultFallbackPollInterval
		}
	} else if changeDetection == ChangeDetectionSSE && pollInterval > 0 {
		debug("PollInterval is ignored with ChangeDetectionSSE; FallbackPollInterval sets the fallback interval")
	}
	fallbackIntervalUsed := changeDetection == ChangeDetectionSSE
	if changeDetection == ChangeDetectionPolling && pollInterval == 0 {
		// Choosing polling is the opt-in, so it needs no interval.
		pollInterval, fallbackIntervalUsed = fallbackInterval, true
	}
	if options.FallbackPollInterval > 0 && !fallbackIntervalUsed {
		debug("FallbackPollInterval is ignored: the stream fallback applies only to ChangeDetectionSSE")
	}
	if options.StreamFallback != "" && changeDetection != ChangeDetectionSSE {
		debug("StreamFallback applies only to ChangeDetectionSSE and is ignored")
	}
	if changeDetection == ChangeDetectionNone && options.PollInterval > 0 {
		debug("PollInterval is ignored with ChangeDetectionNone")
	}
	if access == AccessPublic {
		background := "with no background refresh"
		switch {
		case changeDetection == ChangeDetectionSSE && streamFallback == StreamFallbackPolling:
			background = fmt.Sprintf("and polling for changes every %s instead of streaming", formatInterval(fallbackInterval))
		case changeDetection == ChangeDetectionPolling:
			background = fmt.Sprintf("and polling for changes every %s", formatInterval(pollInterval))
		}
		cause, remedy := "No credentials configured", "Pass AuthToken to evaluate every flag and stream changes."
		if options.Public {
			cause, remedy = "Public access selected", "Unset Public and pass AuthToken to evaluate every flag and stream changes."
			if options.AuthToken != "" || hasAuthorization(options.Headers) {
				logger.WarnContext(context.Background(), "Flagship: Credentials are not sent with Public.")
			}
		}
		logger.InfoContext(context.Background(), fmt.Sprintf("Flagship: %s: evaluating public flags only, %s. %s", cause, background, remedy))
	}
	provider := &ClientProvider{
		client:           client,
		hooks:            append([]openfeature.Hook(nil), options.Hooks...),
		access:           access,
		changeDetection:  changeDetection,
		streamFallback:   streamFallback,
		pollInterval:     pollInterval,
		fallbackInterval: fallbackInterval,
		pollWake:         make(chan struct{}, 1),
		inactivity:       options.InactivityDelay,
		logging:          options.Logging,
		logger:           logger,
		events:           make(chan openfeature.Event, 16),
	}
	provider.setStatusLocked(ChangeDetectionModeNone, false, reasonNotInitialized)
	return provider, nil
}

// Metadata returns the provider metadata required by OpenFeature.
func (p *ClientProvider) Metadata() openfeature.Metadata {
	return openfeature.Metadata{Name: "Flagship Client Provider"}
}

// Hooks returns provider-level hooks.
func (p *ClientProvider) Hooks() []openfeature.Hook {
	return append([]openfeature.Hook(nil), p.hooks...)
}

// EventChannel returns the provider's event channel.
func (p *ClientProvider) EventChannel() <-chan openfeature.Event { return p.events }

// Init initializes the provider without a cancellation-aware context.
func (p *ClientProvider) Init(evalCtx openfeature.EvaluationContext) error {
	return p.InitWithContext(context.Background(), evalCtx)
}

// InitWithContext evaluates every flag for evalCtx and starts change detection.
// A 401 or 403 returns a PROVIDER_FATAL initialization error, except without
// credentials: there it means the app has no public flags, the error is not
// fatal, and the provider keeps polling for a flag that is made public later.
// A 429, a 5xx, a network error, or a timeout also returns an error, but
// change detection keeps running and the provider reports PROVIDER_READY once
// an evaluation succeeds.
func (p *ClientProvider) InitWithContext(ctx context.Context, evalCtx openfeature.EvaluationContext) error {
	return p.load(ctx, evalCtx, true)
}

// Identify re-evaluates every flag for a new context and reconnects change
// detection. The request is unconditional, so the previous context's ETag never
// validates the new context's results. On failure the cache is cleared; after
// a transient failure the provider keeps trying in the background, as in
// InitWithContext.
func (p *ClientProvider) Identify(ctx context.Context, evalCtx openfeature.EvaluationContext) error {
	return p.load(ctx, evalCtx, false)
}

// Shutdown stops background work and clears the cache.
func (p *ClientProvider) Shutdown() { _ = p.ShutdownWithContext(context.Background()) }

// ShutdownWithContext stops background work and clears the cache.
func (p *ClientProvider) ShutdownWithContext(context.Context) error {
	p.supersede(func() { p.fallbackLogged = false })
	return nil
}

// Pause tells the provider the host became inactive, such as a backgrounded
// app. Event streams close after the effective inactivity delay:
// InactivityDelay, else the server's inactivityDelaySec, else 120 seconds.
func (p *ClientProvider) Pause() {
	p.mu.Lock()
	defer p.mu.Unlock()
	session := p.session
	if session == nil || p.pauseTimer != nil {
		return
	}
	delay := p.inactivity
	if delay <= 0 {
		delay = session.inactivityDelay()
	}
	if delay <= 0 {
		delay = defaultInactivityDelay
	}
	p.pauseTimer = time.AfterFunc(delay, session.suspend)
}

// Resume tells the provider the host became active again. A stream closed for
// inactivity reconnects with an unconditional refresh. Without a stream, the
// cache is revalidated with If-None-Match unless change detection is disabled.
func (p *ClientProvider) Resume(ctx context.Context) {
	p.mu.Lock()
	if p.pauseTimer != nil {
		p.pauseTimer.Stop()
		p.pauseTimer = nil
	}
	session, fatal, rejected, epoch := p.session, p.fatal, p.badContext, p.epoch
	p.mu.Unlock()
	if session != nil {
		session.resume()
		if !rejected {
			return
		}
		// The session waits while the context is rejected: check it once.
	}
	if p.changeDetection != ChangeDetectionNone && p.snapshot.Load() != nil && !fatal {
		_, _ = p.refresh(ctx, epoch, refreshRevalidate, configurationHint{}, false)
	}
}

// BooleanEvaluation evaluates a boolean flag from the cache.
func (p *ClientProvider) BooleanEvaluation(_ context.Context, flag string, defaultValue bool, flatCtx openfeature.FlattenedContext) openfeature.BoolResolutionDetail {
	value, detail := resolveCached(p, flag, defaultValue, flatCtx, toBool)
	return openfeature.BoolResolutionDetail{Value: value, ProviderResolutionDetail: detail}
}

// StringEvaluation evaluates a string flag from the cache.
func (p *ClientProvider) StringEvaluation(_ context.Context, flag string, defaultValue string, flatCtx openfeature.FlattenedContext) openfeature.StringResolutionDetail {
	value, detail := resolveCached(p, flag, defaultValue, flatCtx, toString)
	return openfeature.StringResolutionDetail{Value: value, ProviderResolutionDetail: detail}
}

// FloatEvaluation evaluates a float flag from the cache.
func (p *ClientProvider) FloatEvaluation(_ context.Context, flag string, defaultValue float64, flatCtx openfeature.FlattenedContext) openfeature.FloatResolutionDetail {
	value, detail := resolveCached(p, flag, defaultValue, flatCtx, toFloat64)
	return openfeature.FloatResolutionDetail{Value: value, ProviderResolutionDetail: detail}
}

// IntEvaluation evaluates an integer flag from the cache.
func (p *ClientProvider) IntEvaluation(_ context.Context, flag string, defaultValue int64, flatCtx openfeature.FlattenedContext) openfeature.IntResolutionDetail {
	value, detail := resolveCached(p, flag, defaultValue, flatCtx, toInt64)
	return openfeature.IntResolutionDetail{Value: value, ProviderResolutionDetail: detail}
}

// ObjectEvaluation evaluates an object flag from the cache.
func (p *ClientProvider) ObjectEvaluation(_ context.Context, flag string, defaultValue any, flatCtx openfeature.FlattenedContext) openfeature.InterfaceResolutionDetail {
	value, detail := resolveCached(p, flag, defaultValue, flatCtx, toObject)
	return openfeature.InterfaceResolutionDetail{Value: value, ProviderResolutionDetail: detail}
}

func resolveCached[T any](p *ClientProvider, flag string, defaultValue T, flatCtx openfeature.FlattenedContext, convert func(any) (T, error)) (T, openfeature.ProviderResolutionDetail) {
	failed := func(err openfeature.ResolutionError) (T, openfeature.ProviderResolutionDetail) {
		return defaultValue, openfeature.ProviderResolutionDetail{Reason: openfeature.ErrorReason, ResolutionError: err, FlagMetadata: openfeature.FlagMetadata{}}
	}
	snap := p.snapshot.Load()
	if snap == nil {
		return failed(openfeature.NewProviderNotReadyResolutionError("Flagship flags have not been evaluated for a context yet"))
	}
	if len(flatCtx) > 0 {
		if key, err := flatContextKey(flatCtx); err != nil || key != snap.contextKey {
			return failed(openfeature.NewInvalidContextResolutionError("the evaluation context differs from the provider's static context; call Identify with it"))
		}
	}
	entry, ok := snap.flags[flag]
	if !ok {
		if p.access == AccessPublic {
			return failed(openfeature.NewFlagNotFoundResolutionError(publicFlagNotFoundMessage))
		}
		return failed(openfeature.NewFlagNotFoundResolutionError(fmt.Sprintf("Flag %q was not returned by the bulk evaluation", flag)))
	}
	if entry.ErrorCode != "" {
		message := entry.ErrorDetails
		if message == "" {
			message = fmt.Sprintf("Flag %q evaluation failed", flag)
		}
		return failed(bulkResolutionError(entry.ErrorCode, message))
	}
	if EvaluationReason(entry.Reason) == ReasonDisabled {
		return defaultValue, openfeature.ProviderResolutionDetail{Reason: openfeature.DisabledReason, FlagMetadata: toFlagMetadata(entry.Metadata)}
	}
	value, err := convert(entry.Value)
	if err != nil {
		return failed(openfeature.NewTypeMismatchResolutionError(err.Error()))
	}
	reason := entry.Reason
	if reason == "" {
		reason = string(ReasonDefault)
	}
	return value, openfeature.ProviderResolutionDetail{Reason: mapReason(EvaluationReason(reason)), Variant: entry.Variant, FlagMetadata: toFlagMetadata(entry.Metadata)}
}

func bulkResolutionError(code, message string) openfeature.ResolutionError {
	switch code {
	case "FLAG_NOT_FOUND":
		return openfeature.NewFlagNotFoundResolutionError(message)
	case "PARSE_ERROR":
		return openfeature.NewParseErrorResolutionError(message)
	case "TYPE_MISMATCH":
		return openfeature.NewTypeMismatchResolutionError(message)
	case "TARGETING_KEY_MISSING":
		return openfeature.NewTargetingKeyMissingResolutionError(message)
	case "INVALID_CONTEXT":
		return openfeature.NewInvalidContextResolutionError(message)
	default:
		return openfeature.NewGeneralResolutionError(message)
	}
}

func (p *ClientProvider) load(ctx context.Context, evalCtx openfeature.EvaluationContext, initial bool) error {
	var previous *bulkSnapshot
	var notReady bool
	epoch := p.supersede(func() {
		p.evalCtx = evalCtx
		previous = p.snapshot.Load()
		// The application was told the provider is stale or in error, or an
		// earlier evaluation failed: it needs a READY event once this one succeeds.
		notReady = previous == nil || p.stale || p.fatal || p.noPublicFlags || p.badContext
	})

	result, err := p.fetch(ctx, refreshDiscover, configurationHint{})
	if err == nil && result == nil {
		err = newError(ErrorCodeParse, "unexpected 304 for an unconditional bulk evaluation", http.StatusNotModified, nil)
	}
	if err != nil {
		if p.logging {
			p.logger.WarnContext(ctx, "Flagship bulk evaluation failed", "initial", initial, "error", err)
		}
		if isAuthError(err) && p.access == AccessPublic {
			// The app has no public flags yet, or does not exist. Nothing a user
			// does later should need a restart, so serve an empty cache
			// (FLAG_NOT_FOUND) and keep polling.
			empty, snapErr := newBulkSnapshot(evalCtx, &bulkEvaluation{flags: map[string]bulkFlag{}, raw: map[string]string{}})
			if snapErr != nil {
				return snapErr
			}
			p.mu.Lock()
			if epoch == p.epoch {
				p.snapshot.Store(empty)
				p.noPublicFlags = true
				background, cancel := context.WithCancel(context.Background())
				p.cancel = cancel
				p.startBackgroundLocked(background, epoch, nil, false)
			}
			p.mu.Unlock()
			return errors.New(publicNoFlagsMessage)
		}
		if isAuthError(err) {
			return &openfeature.ProviderInitError{ErrorCode: openfeature.ProviderFatalCode, Message: err.Error()}
		}
		if isTransientRefreshError(err) {
			// A rate limit, an outage, or a timeout passes. The call still
			// fails and nothing is cached, but background work keeps trying, so
			// the provider becomes ready without another Init or Identify. A
			// Retry-After the server sent is honoured before the next request.
			p.mu.Lock()
			if epoch == p.epoch {
				p.stale, p.refreshFailed = true, true
				background, cancel := context.WithCancel(context.Background())
				p.cancel = cancel
				p.startBackgroundLocked(background, epoch, nil, true)
			}
			p.mu.Unlock()
		}
		return err
	}
	snap, err := newBulkSnapshot(evalCtx, result)
	if err != nil {
		return err
	}

	p.mu.Lock()
	if epoch != p.epoch {
		p.mu.Unlock()
		return nil
	}
	p.snapshot.Store(snap)
	background, cancel := context.WithCancel(context.Background())
	p.cancel = cancel
	fallbackReason := p.startBackgroundLocked(background, epoch, result.streams, false)
	if !initial {
		if notReady {
			p.emit(openfeature.ProviderReady, openfeature.ProviderEventDetails{})
		}
		p.emitChanged(previous, snap, false, true)
	}
	p.mu.Unlock()
	if fallbackReason != "" {
		p.enterFallback(epoch, fallbackReason)
	}
	return nil
}

// startSessionLocked starts a stream session. waitFirst delays its first
// rediscovery by one reconnect backoff, for a session started without
// descriptors right after a failed evaluation.
func (p *ClientProvider) startSessionLocked(ctx context.Context, epoch uint64, descriptors []eventStreamDescriptor, waitFirst bool) {
	session := &streamSession{provider: p, epoch: epoch, descriptors: descriptors, waitFirst: waitFirst, neverOffered: waitFirst, wake: make(chan struct{}, 1), kick: make(chan struct{}, 1)}
	session.delay.Store(int64(streamInactivityDelay(descriptors)))
	p.session = session
	p.wg.Add(1)
	go func() {
		defer p.wg.Done()
		session.run(ctx)
	}()
}

// endSession detaches a session that is about to exit on its own.
func (p *ClientProvider) endSession(session *streamSession) bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.session != session {
		return false
	}
	p.session = nil
	return true
}

// supersede ends the current session and returns the new epoch. It runs
// capture, then clears the cache and the state in the same critical section, so
// that a refresh still in flight cannot apply its result. Then it waits for the
// background work to stop.
func (p *ClientProvider) supersede(capture func()) (epoch uint64) {
	p.mu.Lock()
	p.epoch++
	epoch = p.epoch
	capture()
	p.snapshot.Store(nil)
	p.stale, p.fatal, p.noPublicFlags, p.badContext = false, false, false, false
	p.refreshFailed, p.streamLost = false, false
	p.fallbackReason = ""
	p.setStatusLocked(ChangeDetectionModeNone, false, reasonNotInitialized)
	if p.cancel != nil {
		p.cancel()
		p.cancel = nil
	}
	if p.pauseTimer != nil {
		p.pauseTimer.Stop()
		p.pauseTimer = nil
	}
	p.session = nil
	p.mu.Unlock()
	p.wg.Wait()
	return epoch
}

// fetch issues one bulk request: refreshDiscover is unconditional and requests
// event streams (forwarding the metadata of a still-pending event, if any),
// refreshHint forwards event metadata, and refreshRevalidate sends the stored
// ETag. A nil result means 304 Not Modified.
func (p *ClientProvider) fetch(ctx context.Context, kind refreshKind, hint configurationHint) (*bulkEvaluation, error) {
	p.mu.Lock()
	blockedUntil, blockedStatus, evalCtx, session := p.blockedUntil, p.blockedStatus, p.evalCtx, p.session
	p.mu.Unlock()
	if wait := time.Until(blockedUntil); wait > 0 {
		return nil, &rateLimitError{status: blockedStatus, retryAfter: wait, deferred: true}
	}
	var responseETag string
	if snap := p.snapshot.Load(); snap != nil {
		responseETag = snap.responseETag
	}
	// Only a provider that can stream asks for event streams. The public
	// endpoint has none, so the discovery header is never sent to it.
	streams := p.changeDetection == ChangeDetectionSSE && p.access != AccessPublic
	request := bulkRequest{}
	switch kind {
	case refreshDiscover:
		request = bulkRequest{flagConfigEtag: hint.ETag, flagConfigLastModified: hint.lastModified(), requestEventStream: streams}
	case refreshHint:
		request = bulkRequest{ifNoneMatch: responseETag, flagConfigEtag: hint.ETag, flagConfigLastModified: hint.lastModified()}
	case refreshRevalidate:
		// A poll without a connected stream doubles as stream discovery.
		request = bulkRequest{ifNoneMatch: responseETag, requestEventStream: streams && (session == nil || !session.connected.Load())}
	}
	result, err := p.client.fetchBulk(ctx, flattenContext(evalCtx), request)
	var limited *rateLimitError
	if errors.As(err, &limited) && limited.retryAfter > 0 && !limited.deferred {
		p.mu.Lock()
		p.blockedUntil, p.blockedStatus = time.Now().Add(limited.retryAfter), limited.status
		p.mu.Unlock()
	}
	return result, err
}

// errRefreshSuperseded reports a refresh abandoned because the provider was
// shut down, re-identified, or stopped by a fatal error.
var errRefreshSuperseded = errors.New("refresh superseded")

// refresh applies one refresh. A nil result with a nil error means 304.
func (p *ClientProvider) refresh(ctx context.Context, epoch uint64, kind refreshKind, hint configurationHint, notification bool) (*bulkEvaluation, error) {
	p.refreshMu.Lock()
	defer p.refreshMu.Unlock()
	if !p.current(epoch) {
		return nil, errRefreshSuperseded
	}
	result, err := p.fetch(ctx, kind, hint)
	if err != nil {
		if !p.current(epoch) || ctx.Err() != nil {
			return nil, errRefreshSuperseded
		}
		p.handleRefreshError(epoch, err)
		return nil, err
	}
	p.mu.Lock()
	evalCtx := p.evalCtx
	live := p.currentLocked(epoch)
	p.mu.Unlock()
	if !live {
		return nil, errRefreshSuperseded
	}
	// Building the snapshot can take a while, so it is done before the lock.
	var snap *bulkSnapshot
	if result != nil {
		if snap, err = newBulkSnapshot(evalCtx, result); err != nil {
			p.markStale(epoch, err.Error())
			return nil, err
		}
	}
	applied, unadvertised := p.applyRefresh(epoch, kind, snap, notification)
	if !applied {
		return nil, errRefreshSuperseded
	}
	if unadvertised {
		p.enterFallback(epoch, reasonNoStream)
	}
	return result, nil
}

// applyRefresh stores a snapshot, or nil for a 304, and does everything that
// follows from it. It reports false, changing nothing, if the session has
// ended. unadvertised means the caller must enter the stream fallback.
func (p *ClientProvider) applyRefresh(epoch uint64, kind refreshKind, snap *bulkSnapshot, notification bool) (applied, unadvertised bool) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if !p.currentLocked(epoch) {
		return false, false
	}
	previous := p.snapshot.Load()
	if snap != nil {
		p.snapshot.Store(snap)
	}
	p.recoverLocked()
	if snap == nil {
		return true, false
	}
	// A poll reports only flags whose evaluation changed. A refetch for an
	// event or a reconnect also reports a new configuration version.
	p.emitChanged(previous, snap, notification, kind != refreshRevalidate)
	if p.changeDetection == ChangeDetectionSSE && p.access != AccessPublic && p.cancel != nil &&
		len(streamURLs(snap.streams, p.bulkURL())) > 0 {
		if p.session == nil {
			background, cancel := context.WithCancel(context.Background())
			previousCancel := p.cancel
			p.cancel = func() { previousCancel(); cancel() }
			p.startSessionLocked(background, epoch, snap.streams, false)
		} else if kind == refreshRevalidate && !p.session.connected.Load() {
			// A poll found a stream while the session is backing off: connect at once.
			p.session.offer(snap.streams)
		}
	}
	// The evaluation that failed at Init or Identify has now succeeded
	// without advertising a stream: this is the ordinary fallback.
	return true, p.fallbackReason == reasonLoadFailed && p.session == nil
}

func (p *ClientProvider) current(epoch uint64) bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.currentLocked(epoch)
}

func (p *ClientProvider) currentLocked(epoch uint64) bool { return epoch == p.epoch && !p.fatal }

func (p *ClientProvider) emitChanged(previous, current *bulkSnapshot, force, versionCounts bool) {
	if current == nil {
		return
	}
	var old map[string]string
	if previous != nil {
		old = previous.raw
	}
	keys := map[string]struct{}{}
	for key := range old {
		keys[key] = struct{}{}
	}
	for key := range current.raw {
		keys[key] = struct{}{}
	}
	var changed []string
	for key := range keys {
		if old[key] != current.raw[key] {
			changed = append(changed, key)
		}
	}
	sort.Strings(changed)
	versionChanged := versionCounts && previous != nil && current.configurationVersion != "" && current.configurationVersion != previous.configurationVersion
	if force || len(changed) > 0 || versionChanged {
		p.emit(openfeature.ProviderConfigChange, openfeature.ProviderEventDetails{FlagChanges: changed})
	}
}

func (p *ClientProvider) markStale(epoch uint64, message string) {
	p.mu.Lock()
	if !p.currentLocked(epoch) {
		p.mu.Unlock()
		return
	}
	p.refreshFailed = true
	notify := !p.stale && p.snapshot.Load() != nil
	p.stale = p.stale || notify
	if notify {
		p.emit(openfeature.ProviderStale, openfeature.ProviderEventDetails{Message: message})
	}
	p.mu.Unlock()
	if p.logging {
		p.logger.WarnContext(context.Background(), "Flagship refresh failed; keeping cached flags", "error", message)
	}
}

const streamInterruptedMessage = "configuration stream interrupted"

// loseStream records that a stream is down while no polling stands in for it.
// The provider stays STALE until a stream connects.
func (p *ClientProvider) loseStream(epoch uint64) {
	p.mu.Lock()
	if epoch != p.epoch || p.fatal {
		p.mu.Unlock()
		return
	}
	first := !p.streamLost
	p.streamLost = true
	// A rejected context was already reported as an error; recover reports the
	// stale state once the context is accepted.
	notify := !p.stale && !p.badContext && p.snapshot.Load() != nil
	p.stale = p.stale || notify
	if notify {
		p.emit(openfeature.ProviderStale, openfeature.ProviderEventDetails{Message: streamInterruptedMessage})
	}
	p.mu.Unlock()
	if first && p.logging {
		p.logger.WarnContext(context.Background(), "Flagship: "+streamInterruptedMessage+"; keeping cached flags")
	}
}

// endStreamLossLocked clears streamLost, and reports PROVIDER_READY if nothing
// else keeps the provider stale.
func (p *ClientProvider) endStreamLossLocked() {
	if !p.streamLost {
		return
	}
	p.streamLost = false
	if !p.stale || p.refreshFailed || p.badContext {
		return
	}
	p.stale = false
	p.emit(openfeature.ProviderReady, openfeature.ProviderEventDetails{})
}

// contextRejected reports whether the server answered 400 to this context.
func (p *ClientProvider) contextRejected() bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.badContext
}

// handleRefreshError reports a failed refresh to the application, unless the
// refresh belongs to a session that has ended.
func (p *ClientProvider) handleRefreshError(epoch uint64, err error) {
	var limited *rateLimitError
	switch {
	case isAuthError(err) && p.access == AccessPublic:
		p.publicFlagsGone(epoch)
	case isAuthError(err):
		p.fail(epoch, err.Error())
	case isBadRequestError(err):
		p.rejectContext(epoch, err.Error())
	case errors.As(err, &limited) && limited.retryAfter > 0:
		p.markStale(epoch, limited.staleMessage(p.access))
	default:
		p.markStale(epoch, err.Error())
	}
}

// publicFlagsGone handles a 401 from the public endpoint after initialization:
// the app has no public flags any more. The cache is cleared, because its
// flags are no longer public, and polling continues at a longer interval.
func (p *ClientProvider) publicFlagsGone(epoch uint64) {
	p.mu.Lock()
	evalCtx := p.evalCtx
	p.mu.Unlock()
	empty, buildErr := newBulkSnapshot(evalCtx, &bulkEvaluation{flags: map[string]bulkFlag{}, raw: map[string]string{}})
	p.mu.Lock()
	if !p.currentLocked(epoch) {
		p.mu.Unlock()
		return
	}
	first := !p.noPublicFlags
	p.noPublicFlags = true
	p.stale, p.refreshFailed = false, false
	if !first {
		p.mu.Unlock()
		return
	}
	// Nothing was cached if the first evaluation for this context failed.
	message := publicFlagsGoneMessage
	if p.snapshot.Load() == nil {
		message = publicNoFlagsMessage
	}
	if buildErr == nil {
		p.snapshot.Store(empty)
	}
	p.emit(openfeature.ProviderError, openfeature.ProviderEventDetails{Message: message})
	p.mu.Unlock()
	if p.logging {
		p.logger.WarnContext(context.Background(), "Flagship: "+message)
	}
}

// rejectContext handles a 400: the server rejected the evaluation context, so
// refreshing again is pointless until Identify supplies another one.
func (p *ClientProvider) rejectContext(epoch uint64, message string) {
	p.mu.Lock()
	if !p.currentLocked(epoch) || p.badContext {
		p.mu.Unlock()
		return
	}
	p.badContext = true
	p.syncStatusLocked()
	p.emit(openfeature.ProviderError, openfeature.ProviderEventDetails{Message: message, ErrorCode: openfeature.InvalidContextCode})
	p.mu.Unlock()
	if p.logging {
		p.logger.WarnContext(context.Background(), "Flagship refresh was rejected; not retrying until the context changes", "error", message)
	}
}

// recoverLocked records a successful refresh. It reports PROVIDER_READY unless
// a stream is down with nothing polling in its place.
func (p *ClientProvider) recoverLocked() {
	rejected, inError := p.badContext, p.noPublicFlags || p.badContext
	notify := p.stale || inError
	p.refreshFailed, p.noPublicFlags, p.badContext = false, false, false
	if rejected {
		p.syncStatusLocked()
	}
	stillStale, wasStale := p.streamLost, p.stale
	p.stale = stillStale
	if notify {
		// The polling schedule depends on the flags just cleared.
		p.wakePoller()
	}
	if rejected && p.session != nil {
		p.session.wakeUp()
	}
	switch {
	case stillStale && (inError || !wasStale):
		p.emit(openfeature.ProviderStale, openfeature.ProviderEventDetails{Message: streamInterruptedMessage})
	case !stillStale && notify:
		p.emit(openfeature.ProviderReady, openfeature.ProviderEventDetails{})
	}
}

// fail stops background refreshes after the server rejects the credentials.
func (p *ClientProvider) fail(epoch uint64, message string) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if !p.currentLocked(epoch) {
		return
	}
	p.fatal = true
	if p.cancel != nil {
		p.cancel()
	}
	p.session = nil
	p.fallbackReason = ""
	p.setStatusLocked(ChangeDetectionModeNone, false, reasonFatal)
	p.emit(openfeature.ProviderError, openfeature.ProviderEventDetails{Message: message, ErrorCode: openfeature.ProviderFatalCode})
}

// emit never blocks, so it can be called with p.mu held.
func (p *ClientProvider) emit(eventType openfeature.EventType, details openfeature.ProviderEventDetails) {
	select {
	case p.events <- openfeature.Event{ProviderName: p.Metadata().Name, EventType: eventType, ProviderEventDetails: details}:
	default:
	}
}

func (p *ClientProvider) bulkURL() string {
	endpoint, _ := p.client.bulkEndpoint()
	return endpoint
}

// streamSession holds every advertised event stream open and turns hints into
// refreshes. Stream URLs carry short-lived credentials, so a dropped connection is
// replaced by rediscovering fresh descriptors, never by reopening an old URL.
type streamSession struct {
	provider    *ClientProvider
	epoch       uint64
	descriptors []eventStreamDescriptor
	// pending is a change event whose refetch has not succeeded yet. Only the
	// session goroutine touches it. It outlives a dropped connection so the
	// rediscovery refetch carries the same hint.
	pending   *pendingChange
	connected atomic.Bool
	suspended atomic.Bool
	delay     atomic.Int64
	wake      chan struct{}
	// kick ends a reconnect backoff early when a fallback poll found a stream.
	kick chan struct{}
	// waitFirst makes run wait one reconnect backoff before its first
	// rediscovery. Only the session goroutine touches it.
	waitFirst bool
	// neverOffered is set for a session started after a failed evaluation until
	// a response advertises a stream. Only the session goroutine touches it.
	neverOffered bool
	mu           sync.Mutex
	stopListen   context.CancelFunc
	offered      []eventStreamDescriptor
	// openedAt and delivered describe the last connection: when its streams had
	// all opened, and whether it carried an event. listen sets them.
	openedAt  time.Time
	delivered bool
}

// offer hands the session stream descriptors from a fallback poll.
func (s *streamSession) offer(descriptors []eventStreamDescriptor) {
	s.mu.Lock()
	s.offered = descriptors
	s.mu.Unlock()
	select {
	case s.kick <- struct{}{}:
	default:
	}
}

func (s *streamSession) takeOffered() []eventStreamDescriptor {
	s.mu.Lock()
	defer s.mu.Unlock()
	offered := s.offered
	s.offered = nil
	return offered
}

func (s *streamSession) inactivityDelay() time.Duration { return time.Duration(s.delay.Load()) }

func (s *streamSession) suspend() {
	s.suspended.Store(true)
	s.mu.Lock()
	if s.stopListen != nil {
		s.stopListen()
	}
	s.mu.Unlock()
}

func (s *streamSession) resume() {
	if s.suspended.CompareAndSwap(true, false) {
		s.wakeUp()
	}
}

// wakeUp makes run check again whether it is suspended or its context rejected.
func (s *streamSession) wakeUp() {
	select {
	case s.wake <- struct{}{}:
	default:
	}
}

func (s *streamSession) run(ctx context.Context) {
	p := s.provider
	delay := streamReconnectBaseDelay
	descriptors := s.descriptors
	// failures counts consecutive attempts that did not open every stream.
	failures := 0
	for ctx.Err() == nil && p.current(s.epoch) {
		if s.suspended.Load() {
			select {
			case <-ctx.Done():
				return
			case <-s.wake:
			}
			continue
		}
		if p.contextRejected() {
			// Every rediscovery would be answered 400 too: wait until another
			// refresh succeeds. Identify replaces the session.
			p.loseStreamToRejection(s.epoch)
			select {
			case <-ctx.Done():
				return
			case <-s.wake:
			}
			continue
		}
		if s.waitFirst {
			// The evaluation just failed: back off before asking again.
			s.waitFirst = false
			wait := time.NewTimer(delay/2 + time.Duration(rand.Int63n(int64(delay)+1)))
			select {
			case <-ctx.Done():
				wait.Stop()
				return
			case <-wait.C:
			}
			delay = min(maxStreamReconnectDelay, delay*2)
			continue
		}
		discovered := descriptors != nil
		if !discovered {
			// The rediscovery refetch doubles as the catch-up refetch OFREP requires after reconnecting.
			change := pendingChange{}
			if s.pending != nil {
				change = *s.pending
			}
			result, err := p.refresh(ctx, s.epoch, refreshDiscover, change.configurationHint, false)
			if err == nil && result != nil {
				descriptors, discovered = result.streams, true
				if change.settledBy(result.configurationVersion, result.responseETag) {
					s.pending = nil
				}
			}
			if err != nil && !isTransientRefreshError(err) {
				s.pending = nil
			}
			if p.contextRejected() {
				continue
			}
		}
		urls := streamURLs(descriptors, p.bulkURL())
		if delay := streamInactivityDelay(descriptors); delay > 0 {
			s.delay.Store(int64(delay))
		}
		descriptors = nil
		unadvertised := discovered && len(urls) == 0
		s.neverOffered = s.neverOffered && len(urls) == 0
		if unadvertised && (p.streamFallback == StreamFallbackPolling || s.neverOffered) && p.endSession(s) {
			// The server stopped advertising a stream. Fallback polls double as
			// discovery and start a new session once one is advertised again.
			// Without them, a session that only existed to retry a failed
			// evaluation is done, as after an Init that found no stream.
			p.enterFallback(s.epoch, reasonNoStream)
			return
		}
		connected, capacity := false, false
		if len(urls) > 0 {
			connected, capacity = s.listen(ctx, urls)
		}
		if connected {
			if s.delivered || time.Since(s.openedAt) >= streamStableDuration {
				// A stream that closes as soon as it opens keeps backing off.
				delay = streamReconnectBaseDelay
			}
			failures = 0
			// Descriptors offered while this connection was opening are spent.
			s.takeOffered()
			select {
			case <-s.kick:
			default:
			}
		}
		if ctx.Err() != nil || s.suspended.Load() {
			continue
		}
		if !connected {
			// A full stream (429) starts the fallback at once. Other failures
			// start it on the second in a row, so one dropped connection that
			// reconnects straight away never polls.
			failures++
			if capacity {
				p.enterFallback(s.epoch, reasonStreamCapacity)
			} else if unadvertised {
				// Without the polling fallback the session stays to rediscover.
				p.enterFallback(s.epoch, reasonNoStream)
			} else if failures >= 2 {
				p.enterFallback(s.epoch, reasonStreamDown)
			}
		}
		if !s.neverOffered && !p.fallbackPolling() {
			// While fallback polls keep the cache current, they decide staleness.
			p.loseStream(s.epoch)
		}
		wait := time.NewTimer(delay/2 + time.Duration(rand.Int63n(int64(delay)+1)))
		select {
		case <-ctx.Done():
			wait.Stop()
			return
		case <-wait.C:
		case <-s.kick:
			wait.Stop()
			descriptors = s.takeOffered()
		}
		delay = min(maxStreamReconnectDelay, delay*2)
	}
}

// listen holds every stream until one ends. connected reports whether all of
// them opened; capacity reports a 429 from a stream, which means the app's
// subscriber capacity or the stream rate limit is exhausted.
func (s *streamSession) listen(parent context.Context, urls []string) (connected, capacity bool) {
	ctx, cancel := context.WithCancel(parent)
	s.mu.Lock()
	s.stopListen = cancel
	s.mu.Unlock()
	defer cancel()
	s.openedAt, s.delivered = time.Time{}, false
	if s.suspended.Load() {
		// Suspended while rediscovering, before there was a stream to close.
		return false, false
	}

	hints := make(chan pendingChange, 16)
	closed := make(chan struct{}, len(urls))
	var open atomic.Int32
	var full atomic.Bool
	var readers sync.WaitGroup
	for _, address := range urls {
		readers.Add(1)
		go func() {
			defer readers.Done()
			defer func() { closed <- struct{}{} }()
			response, stop, err := s.provider.client.openStream(ctx, address)
			if err != nil {
				var status *streamStatusError
				if errors.As(err, &status) && status.status == http.StatusTooManyRequests {
					full.Store(true)
				}
				return
			}
			defer stop()
			defer response.Body.Close()
			if int(open.Add(1)) == len(urls) {
				s.openedAt = time.Now()
				s.connected.Store(true)
				s.provider.streamConnected(s.epoch)
			}
			_ = readConfigurationEvents(response.Body, func(hint configurationHint) error {
				change := pendingChange{configurationHint: hint}
				if snap := s.provider.snapshot.Load(); snap != nil {
					change.appliedConfigurationVersion = snap.configurationVersion
				}
				select {
				case hints <- change:
					return nil
				case <-ctx.Done():
					return ctx.Err()
				}
			})
		}()
	}
	defer func() {
		cancel()
		readers.Wait()
		s.connected.Store(false)
	}()

	retry := time.NewTimer(time.Hour)
	retry.Stop()
	defer retry.Stop()
	attempt := 0
	if s.pending != nil {
		// A stream found by a fallback poll opens without a rediscovery
		// refetch, so an event that was pending is refetched here.
		retry.Reset(0)
	}
	for {
		select {
		case <-ctx.Done():
			return int(open.Load()) == len(urls), full.Load()
		case <-closed:
			// An event read just before the stream ended is still owed a refetch.
			for {
				select {
				case change := <-hints:
					s.delivered = true
					s.pending = &change
					continue
				default:
				}
				return int(open.Load()) == len(urls), full.Load()
			}
		case change := <-hints:
			s.delivered = true
			// Coalesce bursts, including one change announced on several streams.
			timer := time.NewTimer(hintCoalesceWindow)
			done := false
			for !done {
				select {
				case next := <-hints:
					change = next
				case <-timer.C:
					done = true
				}
			}
			// A later event supersedes one that is still pending.
			s.pending = &change
			attempt = 0
		case <-retry.C:
		}
		if s.pending == nil {
			continue
		}
		// The event stays pending while its refetch fails transiently, such as a
		// 503 for a version the server cannot confirm yet, so the change is
		// applied without waiting for another event. A refetch that succeeds
		// with the version from before the event is retried only a limited
		// number of times.
		transient, done := s.refreshFor(ctx, *s.pending, attempt == 0)
		if done || (!transient && attempt >= len(hintRetryDelays)) {
			s.pending = nil
			retry.Stop()
			continue
		}
		retry.Reset(hintRetryDelays[min(attempt, len(hintRetryDelays)-1)])
		attempt++
	}
}

// refreshFor refreshes once for a change event. done reports that the observed
// version settles the event (see settledBy) or that retrying cannot help; transient
// reports a failure worth retrying for as long as the event is pending.
func (s *streamSession) refreshFor(ctx context.Context, change pendingChange, notification bool) (transient, done bool) {
	p := s.provider
	result, err := p.refresh(ctx, s.epoch, refreshHint, change.configurationHint, notification)
	if err != nil {
		transient = isTransientRefreshError(err)
		return transient, !transient && !errors.Is(err, errRefreshSuperseded) && isBadRequestError(err)
	}
	if result != nil {
		return false, change.settledBy(result.configurationVersion, result.responseETag)
	}
	snap := p.snapshot.Load()
	if snap == nil || snap.configurationVersion == "" {
		// A 304 for a cached response without a version says nothing about the event.
		return false, change.pendingConfigurationVersion() == ""
	}
	return false, change.settledBy(snap.configurationVersion, snap.responseETag)
}

func isBadRequestError(err error) bool {
	flagshipErr, ok := asFlagshipError(err)
	return ok && (flagshipErr.StatusCode == http.StatusBadRequest || flagshipErr.Code == ErrorCodeInvalidContext)
}

func (c *FlagshipClient) fetchBulk(ctx context.Context, flatCtx openfeature.FlattenedContext, request bulkRequest) (*bulkEvaluation, error) {
	endpoint, err := c.bulkEndpoint()
	if err != nil {
		return nil, err
	}
	normalized, err := normalizeContext(flatCtx)
	if err != nil {
		return nil, err
	}
	body, err := json.Marshal(struct {
		Context map[string]any `json:"context"`
	}{Context: normalized.values})
	if err != nil {
		return nil, newError(ErrorCodeInvalidContext, fmt.Sprintf("failed to serialize evaluation context: %v", err), 0, err)
	}
	u, _ := url.Parse(endpoint)
	query := u.Query()
	if request.flagConfigEtag != "" {
		query.Set("flagConfigEtag", request.flagConfigEtag)
	}
	if request.flagConfigLastModified != "" {
		query.Set("flagConfigLastModified", request.flagConfigLastModified)
	}
	u.RawQuery = query.Encode()
	built := evaluationRequest{method: http.MethodPost, url: u.String(), body: body}
	if request.requestEventStream && c.access != AccessPublic {
		built.extraHeaders = http.Header{"Flagship-Event-Stream": []string{"sse"}}
	}
	return fetchWithRetry(ctx, c, built, request.ifNoneMatch, parseBulkEvaluation)
}

func parseBulkEvaluation(resp *http.Response) (*bulkEvaluation, error) {
	switch {
	case resp.StatusCode == http.StatusNotModified:
		return nil, nil
	case resp.StatusCode == http.StatusTooManyRequests:
		return nil, &rateLimitError{status: resp.StatusCode, retryAfter: parseRetryAfter(resp.Header.Get("Retry-After"), time.Now())}
	case resp.StatusCode == http.StatusServiceUnavailable && resp.Header.Get("Retry-After") != "":
		// With Retry-After a 503 is deliberate, such as public evaluation being
		// switched off: wait as told instead of retrying at once.
		if wait := parseRetryAfter(resp.Header.Get("Retry-After"), time.Now()); wait > 0 {
			return nil, &rateLimitError{status: resp.StatusCode, retryAfter: wait}
		}
		return nil, newError(ErrorCodeNetwork, "bulk evaluation returned HTTP 503", resp.StatusCode, nil)
	case resp.StatusCode == http.StatusUnauthorized || resp.StatusCode == http.StatusForbidden:
		return nil, newError(ErrorCodeBadRequest, fmt.Sprintf("bulk evaluation returned HTTP %d", resp.StatusCode), resp.StatusCode, nil)
	case resp.StatusCode == http.StatusNotFound:
		return nil, newError(ErrorCodeFlagNotFound, "bulk evaluation returned HTTP 404", resp.StatusCode, nil)
	case resp.StatusCode == http.StatusBadRequest:
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 64<<10))
		return nil, newError(ErrorCodeBadRequest, errorDetail(body, "bulk evaluation returned HTTP 400"), resp.StatusCode, nil)
	case resp.StatusCode != http.StatusOK:
		return nil, newError(ErrorCodeNetwork, fmt.Sprintf("bulk evaluation returned HTTP %d", resp.StatusCode), resp.StatusCode, nil)
	}
	var envelope struct {
		Flags    []json.RawMessage `json:"flags"`
		Metadata struct {
			Version string `json:"version"`
		} `json:"metadata"`
		EventStreams []eventStreamDescriptor `json:"eventStreams"`
	}
	body, err := readBody(resp, io.LimitReader(resp.Body, 16<<20))
	if err != nil {
		return nil, err
	}
	if err := json.Unmarshal(body, &envelope); err != nil || envelope.Flags == nil {
		return nil, newError(ErrorCodeParse, "invalid bulk evaluation response", resp.StatusCode, err)
	}
	result := &bulkEvaluation{
		flags:                make(map[string]bulkFlag, len(envelope.Flags)),
		raw:                  make(map[string]string, len(envelope.Flags)),
		responseETag:         resp.Header.Get("ETag"),
		configurationVersion: envelope.Metadata.Version,
		streams:              envelope.EventStreams,
	}
	for _, raw := range envelope.Flags {
		decoder := json.NewDecoder(strings.NewReader(string(raw)))
		decoder.UseNumber()
		var entry bulkFlag
		if decoder.Decode(&entry) != nil || entry.Key == "" {
			continue
		}
		result.flags[entry.Key] = entry
		result.raw[entry.Key] = string(raw)
	}
	return result, nil
}

// parseRetryAfter reads a Retry-After delay in seconds or an HTTP date.
func parseRetryAfter(value string, now time.Time) time.Duration {
	value = strings.TrimSpace(value)
	if seconds, err := strconv.ParseInt(value, 10, 64); err == nil && seconds >= 0 {
		return time.Duration(seconds) * time.Second
	}
	if date, err := http.ParseTime(value); err == nil {
		return max(0, date.Sub(now))
	}
	return 0
}

func isAuthError(err error) bool {
	flagshipErr, ok := asFlagshipError(err)
	return ok && (flagshipErr.StatusCode == http.StatusUnauthorized || flagshipErr.StatusCode == http.StatusForbidden)
}

func newBulkSnapshot(evalCtx openfeature.EvaluationContext, result *bulkEvaluation) (*bulkSnapshot, error) {
	key, err := flatContextKey(flattenContext(evalCtx))
	if err != nil {
		return nil, err
	}
	return &bulkSnapshot{contextKey: key, bulkEvaluation: *result}, nil
}

func flattenContext(evalCtx openfeature.EvaluationContext) openfeature.FlattenedContext {
	flat := openfeature.FlattenedContext{}
	for key, value := range evalCtx.Attributes() {
		flat[key] = value
	}
	if targetingKey := evalCtx.TargetingKey(); targetingKey != "" {
		flat[openfeature.TargetingKey] = targetingKey
	}
	return flat
}

func flatContextKey(flatCtx openfeature.FlattenedContext) (string, error) {
	normalized, err := normalizeContext(flatCtx)
	if err != nil {
		return "", err
	}
	encoded, err := json.Marshal(normalized.values)
	return string(encoded), err
}
