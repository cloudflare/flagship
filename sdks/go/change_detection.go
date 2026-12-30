package flagship

import (
	"context"
	"errors"
	"fmt"
	"math/rand"
	"net/http"
	"strings"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// AccessMode says which endpoint a client or provider talks to. It is derived
// from the options once, at construction, and never changes afterwards.
type AccessMode string

const (
	// AccessAuthenticated is AppID plus AccountID with credentials: AuthToken,
	// an Authorization entry in Headers, or a HeadersFactory. Every flag is
	// visible and event streams are available.
	AccessAuthenticated AccessMode = "authenticated"
	// AccessPublic is AppID plus AccountID without credentials. Requests go to
	// the public endpoint, which serves only flags marked public and has no
	// event streams.
	AccessPublic AccessMode = "public"
	// AccessProxied is an explicit Endpoint or OFREPBaseURL, or a custom
	// HTTPClient without credentials. The URL is used as given, because a proxy
	// or transport may add credentials the SDK cannot see, and the provider
	// behaves as authenticated.
	AccessProxied AccessMode = "proxied"
)

// StreamFallback selects what a ClientProvider with ChangeDetectionSSE does
// while it has no working event stream.
type StreamFallback string

const (
	// StreamFallbackPolling polls every FallbackPollInterval until a stream
	// opens. It is the default when a polling interval is set.
	StreamFallbackPolling StreamFallback = "polling"
	// StreamFallbackNone waits for a stream without polling. It is the default
	// when no polling interval is set.
	StreamFallbackNone StreamFallback = "none"
)

// ChangeDetectionMode is how a provider currently learns about changes.
type ChangeDetectionMode string

const (
	ChangeDetectionModeStream  ChangeDetectionMode = "stream"
	ChangeDetectionModePolling ChangeDetectionMode = "polling"
	ChangeDetectionModeNone    ChangeDetectionMode = "none"
)

// ChangeDetectionStatus is a snapshot of how a provider sees changes.
type ChangeDetectionStatus struct {
	// Access is the provider's access mode.
	Access AccessMode
	// Mode is the mechanism in use right now. It is stream from the moment a
	// response advertises a stream, before the connection opens.
	Mode ChangeDetectionMode
	// Fallback is true while polling stands in for an event stream, including
	// the permanent fallback of a provider without credentials.
	Fallback bool
	// Reason explains a fallback or the absence of change detection.
	Reason string
	// Since is when Mode, Fallback, or Reason last changed.
	Since time.Time
}

const (
	reasonNoCredentials  = "no credentials"
	reasonNoStream       = "no event stream advertised"
	reasonStreamCapacity = "stream capacity reached"
	reasonStreamDown     = "stream unavailable"
	reasonNotInitialized = "not initialized"
	reasonNoPollInterval = "PollInterval is not set"
	reasonFatal          = "authorization failed"
	reasonLoadFailed     = "evaluation failed"
	reasonBadContext     = "evaluation context rejected"

	publicFlagNotFoundMessage = "Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags."
	publicNoFlagsMessage      = "This app has no public flags, or doesn't exist. Mark a flag public, check AccountID and AppID, or pass AuthToken to evaluate private flags."
	publicFlagsGoneMessage    = "No public flags remain"
)

// Timing knobs. They are variables so tests can shorten them.
var (
	// minPollInterval is the lowest PollInterval and FallbackPollInterval.
	minPollInterval = 5 * time.Second
	// defaultFallbackPollInterval applies with credentials or through a proxy.
	defaultFallbackPollInterval = 60 * time.Second
	// defaultPublicPollInterval applies without credentials.
	defaultPublicPollInterval = 30 * time.Second
	// maxPollBackoff caps the exponential backoff after failed polls.
	maxPollBackoff = 5 * time.Minute
	// noPublicFlagsMinInterval is the shortest interval between polls while a
	// public app answers 401.
	noPublicFlagsMinInterval = 2 * time.Minute
	// pollJitter spreads polls by ±10%.
	pollJitter = func(interval time.Duration) time.Duration {
		if interval <= 0 {
			return interval
		}
		return interval - interval/10 + time.Duration(rand.Int63n(int64(interval)/5+1))
	}
)

const noPublicFlagsIntervalFactor = 5

// resolveAccess derives the access mode from the options.
func resolveAccess(options Options) AccessMode {
	if options.Endpoint != "" {
		return AccessProxied
	}
	if options.AuthToken != "" || options.HeadersFactory != nil || hasAuthorization(options.Headers) {
		return AccessAuthenticated
	}
	if options.HTTPClient != nil {
		return AccessProxied
	}
	return AccessPublic
}

func hasAuthorization(headers http.Header) bool {
	for key, values := range headers {
		if !strings.EqualFold(key, "Authorization") {
			continue
		}
		// An empty value, such as one built from an unset environment
		// variable, is not a credential.
		for _, value := range values {
			if strings.TrimSpace(value) != "" {
				return true
			}
		}
	}
	return false
}

// formatInterval renders an interval the way the log messages spell it.
func formatInterval(interval time.Duration) string {
	if interval >= time.Second && interval%time.Second == 0 {
		return fmt.Sprintf("%d s", interval/time.Second)
	}
	return interval.String()
}

// retryAfterSeconds rounds a Retry-After wait up to whole seconds for messages.
func retryAfterSeconds(wait time.Duration) int64 {
	return int64((wait + time.Second - 1) / time.Second)
}

// clampPollInterval raises an interval below the minimum, warning once.
func clampPollInterval(logger Logger, name string, interval time.Duration) time.Duration {
	if interval <= 0 || interval >= minPollInterval {
		return interval
	}
	logger.WarnContext(context.Background(), fmt.Sprintf("Flagship: %s %s is below the minimum; using %s", name, interval, formatInterval(minPollInterval)))
	return minPollInterval
}

// pollBackoff is the delay after the given number of consecutive failed polls:
// the interval doubled per failure, capped at maxPollBackoff but never below
// the interval itself.
func pollBackoff(interval time.Duration, failures int) time.Duration {
	delay := interval
	for i := 0; i < failures && delay < maxPollBackoff; i++ {
		delay *= 2
	}
	return max(interval, min(delay, maxPollBackoff))
}

// ChangeDetection reports the access mode and how the provider currently sees
// changes: over an event stream, by polling, or not at all.
func (p *ClientProvider) ChangeDetection() ChangeDetectionStatus {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.status
}

func (p *ClientProvider) setStatusLocked(mode ChangeDetectionMode, fallback bool, reason string) {
	waiting := mode == ChangeDetectionModeNone && p.changeDetection == ChangeDetectionSSE && p.access != AccessPublic && p.fallbackReason != ""
	if p.badContext && (mode == ChangeDetectionModePolling || waiting) {
		// Polling and stream rediscovery are off until Identify supplies a context the server accepts.
		mode, fallback, reason = ChangeDetectionModeNone, false, reasonBadContext
	}
	if !p.status.Since.IsZero() && p.status.Mode == mode && p.status.Fallback == fallback && p.status.Reason == reason {
		return
	}
	p.status = ChangeDetectionStatus{Access: p.access, Mode: mode, Fallback: fallback, Reason: reason, Since: time.Now()}
}

// syncStatusLocked recomputes the status from the provider's state, after a
// change that setStatusLocked's callers did not make themselves.
func (p *ClientProvider) syncStatusLocked() {
	switch {
	case p.fatal:
		p.setStatusLocked(ChangeDetectionModeNone, false, reasonFatal)
	case p.cancel == nil:
		p.setStatusLocked(ChangeDetectionModeNone, false, reasonNotInitialized)
	case p.changeDetection == ChangeDetectionNone:
		p.setStatusLocked(ChangeDetectionModeNone, false, "")
	case p.changeDetection == ChangeDetectionPolling && p.pollInterval > 0:
		p.setStatusLocked(ChangeDetectionModePolling, false, "")
	case p.changeDetection == ChangeDetectionPolling:
		p.setStatusLocked(ChangeDetectionModeNone, false, reasonNoPollInterval)
	case p.fallbackReason == "":
		p.setStatusLocked(ChangeDetectionModeStream, false, "")
	case p.streamFallback == StreamFallbackPolling:
		p.setStatusLocked(ChangeDetectionModePolling, true, p.fallbackReason)
	default:
		p.setStatusLocked(ChangeDetectionModeNone, false, p.fallbackReason)
	}
}

// startBackgroundLocked starts change detection for a freshly loaded context.
// It returns the reason for an immediate stream fallback, if any, which the
// caller passes to enterFallback after releasing p.mu.
//
// failed means the evaluation for this context failed transiently, so nothing
// is cached and no stream is known yet. Background work then retries until an
// evaluation succeeds: the poller where polling applies, and otherwise the
// stream session's rediscovery.
func (p *ClientProvider) startBackgroundLocked(ctx context.Context, epoch uint64, streams []eventStreamDescriptor, failed bool) (fallbackReason string) {
	p.fallbackReason = ""
	poll := false
	switch {
	case p.changeDetection == ChangeDetectionNone:
		p.setStatusLocked(ChangeDetectionModeNone, false, "")
	case p.changeDetection == ChangeDetectionPolling:
		if poll = p.pollInterval > 0; poll {
			p.setStatusLocked(ChangeDetectionModePolling, false, "")
		} else {
			p.setStatusLocked(ChangeDetectionModeNone, false, reasonNoPollInterval)
		}
	case p.access == AccessPublic:
		// No stream is possible without credentials, so the fallback is permanent.
		p.fallbackReason = reasonNoCredentials
		if poll = p.streamFallback == StreamFallbackPolling; poll {
			p.setStatusLocked(ChangeDetectionModePolling, true, reasonNoCredentials)
		} else {
			p.setStatusLocked(ChangeDetectionModeNone, false, reasonNoCredentials)
		}
	case failed:
		p.fallbackReason = reasonLoadFailed
		if poll = p.streamFallback == StreamFallbackPolling; poll {
			p.setStatusLocked(ChangeDetectionModePolling, true, reasonLoadFailed)
		} else {
			p.setStatusLocked(ChangeDetectionModeNone, false, reasonLoadFailed)
			p.startSessionLocked(ctx, epoch, nil, true)
		}
	default:
		poll = p.streamFallback == StreamFallbackPolling
		if len(streamURLs(streams, p.bulkURL())) > 0 {
			p.setStatusLocked(ChangeDetectionModeStream, false, "")
			p.startSessionLocked(ctx, epoch, streams, false)
		} else {
			fallbackReason = reasonNoStream
		}
	}
	if poll {
		p.wg.Add(1)
		go p.pollLoop(ctx, epoch)
	}
	return fallbackReason
}

// enterFallback records that an SSE provider has no working stream. The first
// call for a context wakes the poller. The outage is logged once per provider:
// Identify during an outage does not log it again.
func (p *ClientProvider) enterFallback(epoch uint64, reason string) {
	p.mu.Lock()
	if epoch != p.epoch || p.fatal || p.changeDetection != ChangeDetectionSSE || p.access == AccessPublic {
		p.mu.Unlock()
		return
	}
	first := p.fallbackReason == "" || p.fallbackReason == reasonLoadFailed
	announce := !p.fallbackLogged
	p.fallbackLogged = true
	p.fallbackReason = reason
	polling := p.streamFallback == StreamFallbackPolling
	if polling {
		p.setStatusLocked(ChangeDetectionModePolling, true, reason)
	} else {
		p.setStatusLocked(ChangeDetectionModeNone, false, reason)
	}
	proxyHint := announce && p.access == AccessProxied && reason == reasonNoStream && !p.streamed && !p.proxyWarned
	if proxyHint {
		p.proxyWarned = true
	}
	interval := formatInterval(p.fallbackInterval)
	// Polls keep the cache current from here on, so they decide staleness.
	ready := polling && p.endStreamLossLocked()
	p.mu.Unlock()
	if ready {
		p.emit(openfeature.ProviderReady, openfeature.ProviderEventDetails{})
	}
	if first {
		p.wakePoller()
	}
	if !announce {
		return
	}
	var message string
	switch {
	case proxyHint && polling:
		message = fmt.Sprintf("The server advertised no event stream, so changes are polled every %s. If requests go through a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged.", interval)
	case proxyHint:
		message = "The server advertised no event stream, and StreamFallback is none, so changes are not detected. If requests go through a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged."
	case polling:
		message = fmt.Sprintf("Real-time updates are unavailable (%s). Polling every %s until they resume.", reason, interval)
	default:
		message = fmt.Sprintf("Real-time updates are unavailable (%s). Waiting for them to resume without polling.", reason)
	}
	p.logger.WarnContext(context.Background(), "Flagship: "+message)
}

// streamConnected records that every advertised stream is open, which ends a fallback.
func (p *ClientProvider) streamConnected(epoch uint64) {
	p.mu.Lock()
	if epoch != p.epoch || p.fatal {
		p.mu.Unlock()
		return
	}
	resumed := p.fallbackReason != ""
	announce := p.fallbackLogged
	p.fallbackLogged = false
	p.fallbackReason = ""
	p.streamed = true
	p.setStatusLocked(ChangeDetectionModeStream, false, "")
	ready := p.endStreamLossLocked()
	p.mu.Unlock()
	if ready {
		p.emit(openfeature.ProviderReady, openfeature.ProviderEventDetails{})
	}
	if announce {
		p.logger.InfoContext(context.Background(), "Flagship: Real-time updates resumed.")
	}
	if resumed {
		p.wakePoller()
	}
}

// loseStreamToRejection records that rediscovery stopped because the server
// rejected the evaluation context, so there is no stream until it is accepted.
func (p *ClientProvider) loseStreamToRejection(epoch uint64) {
	p.mu.Lock()
	down := p.fallbackReason != "" && p.fallbackReason != reasonLoadFailed
	p.mu.Unlock()
	if !down {
		p.enterFallback(epoch, reasonStreamDown)
	}
	if !p.fallbackPolling() {
		p.loseStream(epoch)
	}
}

func (p *ClientProvider) wakePoller() {
	select {
	case p.pollWake <- struct{}{}:
	default:
	}
}

// fallbackPolling reports whether polls currently stand in for a stream.
func (p *ClientProvider) fallbackPolling() bool {
	p.mu.Lock()
	defer p.mu.Unlock()
	return p.fallbackReason != "" && p.streamFallback == StreamFallbackPolling
}

// pollPlan reports whether timer polling is due at all right now and at which interval.
func (p *ClientProvider) pollPlan() (active bool, interval time.Duration) {
	p.mu.Lock()
	defer p.mu.Unlock()
	switch p.changeDetection {
	case ChangeDetectionPolling:
		active, interval = p.pollInterval > 0, p.pollInterval
	case ChangeDetectionSSE:
		active, interval = p.fallbackReason != "" && p.streamFallback == StreamFallbackPolling, p.fallbackInterval
	}
	if p.noPublicFlags {
		// The app answered 401: poll rarely, but keep polling so a flag made
		// public later is picked up without a restart.
		interval = max(interval*noPublicFlagsIntervalFactor, noPublicFlagsMinInterval)
	}
	if p.fatal || p.badContext {
		active = false
	}
	return active, interval
}

// pollLoop revalidates the cache on a timer: every PollInterval with
// ChangeDetectionPolling, and every FallbackPollInterval while an SSE provider
// has no working stream. Each wait has ±10% jitter. A 429 or 503 with
// Retry-After is honoured; other failures back off exponentially.
func (p *ClientProvider) pollLoop(ctx context.Context, epoch uint64) {
	defer p.wg.Done()
	timer := time.NewTimer(time.Hour)
	timer.Stop()
	defer timer.Stop()
	armed := false
	failures := 0
	for {
		active, interval := p.pollPlan()
		switch {
		case !active:
			timer.Stop()
			armed = false
			failures = 0
		case !armed:
			timer.Reset(pollJitter(interval))
			armed = true
		}
		select {
		case <-ctx.Done():
			return
		case <-p.pollWake:
			// The schedule changed: a fallback started or ended, or a refresh
			// succeeded after failures. Start the next wait from the new plan
			// instead of finishing one armed for the old interval or backoff.
			timer.Stop()
			armed = false
			failures = 0
			continue
		case <-timer.C:
		}
		armed = false
		_, err := p.refresh(ctx, epoch, refreshRevalidate, configurationHint{}, false)
		if ctx.Err() != nil || !p.current(epoch) {
			return
		}
		_, interval = p.pollPlan()
		var limited *rateLimitError
		switch {
		case err == nil || errors.Is(err, errRefreshSuperseded):
			failures = 0
		case errors.As(err, &limited) && limited.retryAfter > 0:
			timer.Reset(limited.retryAfter)
			armed = true
		case isBadRequestError(err):
			// The context is invalid: pollPlan keeps polling off until Identify
			// supplies another context or another refresh succeeds.
			failures = 0
		case p.access == AccessPublic && isAuthError(err):
			failures = 0
		default:
			failures++
			timer.Reset(pollJitter(pollBackoff(interval, failures)))
			armed = true
		}
	}
}
