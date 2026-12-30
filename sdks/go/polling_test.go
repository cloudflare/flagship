package flagship

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

const (
	appPath        = "/client/v4/accounts/acct/flagship/apps/app"
	authBulkPath   = appPath + "/ofrep/v1/evaluate/flags"
	publicBulkPath = appPath + "/public/ofrep/v1/evaluate/flags"
	publicEvalPath = appPath + "/public/evaluate"
	streamPath     = "/stream"
)

type recordedLog struct{ level, message string }

// recordingLogger captures what a provider logs.
type recordingLogger struct {
	mu      sync.Mutex
	entries []recordedLog
}

func (l *recordingLogger) record(level, message string) {
	l.mu.Lock()
	defer l.mu.Unlock()
	l.entries = append(l.entries, recordedLog{level, message})
}

func (l *recordingLogger) DebugContext(_ context.Context, message string, _ ...any) {
	l.record("DEBUG", message)
}
func (l *recordingLogger) InfoContext(_ context.Context, message string, _ ...any) {
	l.record("INFO", message)
}
func (l *recordingLogger) WarnContext(_ context.Context, message string, _ ...any) {
	l.record("WARN", message)
}
func (l *recordingLogger) ErrorContext(_ context.Context, message string, _ ...any) {
	l.record("ERROR", message)
}

// count returns how many entries at level contain text. An empty level matches all.
func (l *recordingLogger) count(level, text string) int {
	l.mu.Lock()
	defer l.mu.Unlock()
	n := 0
	for _, entry := range l.entries {
		if (level == "" || entry.level == level) && strings.Contains(entry.message, text) {
			n++
		}
	}
	return n
}

type apiRequest struct {
	at     time.Time
	path   string
	header http.Header
	query  url.Values
}

// apiServer records every request it serves.
type apiServer struct {
	*httptest.Server
	mu       sync.Mutex
	requests []apiRequest
}

func newAPIServer(t *testing.T, handle func(w http.ResponseWriter, r *http.Request)) *apiServer {
	t.Helper()
	server := &apiServer{}
	server.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		server.mu.Lock()
		server.requests = append(server.requests, apiRequest{at: time.Now(), path: r.URL.Path, header: r.Header.Clone(), query: r.URL.Query()})
		server.mu.Unlock()
		handle(w, r)
	}))
	t.Cleanup(server.Close)
	return server
}

// bulk returns the recorded requests other than stream connections.
func (s *apiServer) bulk() []apiRequest {
	s.mu.Lock()
	defer s.mu.Unlock()
	var requests []apiRequest
	for _, request := range s.requests {
		if request.path != streamPath {
			requests = append(requests, request)
		}
	}
	return requests
}

// polls returns the conditional requests: only timer polls send If-None-Match
// in these tests, because no change event is ever published.
func (s *apiServer) polls() []apiRequest {
	var polls []apiRequest
	for _, request := range s.bulk() {
		if request.header.Get("If-None-Match") != "" {
			polls = append(polls, request)
		}
	}
	return polls
}

func (s *apiServer) streamAttempts() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	n := 0
	for _, request := range s.requests {
		if request.path == streamPath {
			n++
		}
	}
	return n
}

// serveBulk answers a bulk request, with 304 when the ETag matches and there
// is no stream to advertise.
func serveBulk(w http.ResponseWriter, r *http.Request, etag, version string, flags []map[string]any, streams []map[string]any) {
	if streams == nil && r.Header.Get("If-None-Match") == etag {
		w.WriteHeader(http.StatusNotModified)
		return
	}
	writeBulk(w, etag, version, flags, streams)
}

func holdStream(w http.ResponseWriter, r *http.Request) {
	w.Header().Set("Content-Type", "text/event-stream")
	fmt.Fprint(w, ": connected\n\n")
	w.(http.Flusher).Flush()
	<-r.Context().Done()
}

func streamDescriptor(server *apiServer, ticket int) []map[string]any {
	return []map[string]any{{"type": "sse", "url": fmt.Sprintf("%s%s?ticket=%d", server.URL, streamPath, ticket)}}
}

// setPollTimings changes the polling knobs for one test.
func setPollTimings(t *testing.T, set func()) {
	t.Helper()
	minimum, fallback, public, backoff, noFlags, jitter := minPollInterval, defaultFallbackPollInterval, defaultPublicPollInterval, maxPollBackoff, noPublicFlagsMinInterval, pollJitter
	t.Cleanup(func() {
		minPollInterval, defaultFallbackPollInterval, defaultPublicPollInterval, maxPollBackoff, noPublicFlagsMinInterval, pollJitter = minimum, fallback, public, backoff, noFlags, jitter
	})
	set()
}

func noJitter(interval time.Duration) time.Duration { return interval }

func statusOf(provider *ClientProvider) ChangeDetectionStatus {
	status := provider.ChangeDetection()
	status.Since = time.Time{}
	return status
}

func gaps(requests []apiRequest) []time.Duration {
	var out []time.Duration
	for i := 1; i < len(requests); i++ {
		out = append(out, requests[i].at.Sub(requests[i-1].at))
	}
	return out
}

// ── Access mode ────────────────────────────────────────────────────────────

func TestAccessModeIsDerivedFromOptions(t *testing.T) {
	factoryCalls := 0
	factory := func(context.Context) (http.Header, error) {
		factoryCalls++
		return http.Header{"Authorization": []string{"Bearer rotated"}}, nil
	}
	tests := []struct {
		name     string
		options  Options
		access   AccessMode
		endpoint string
	}{
		{"no credentials", Options{AppID: "app", AccountID: "acct"}, AccessPublic, DefaultBaseURL + publicEvalPath},
		{"no credentials with base URL", Options{AppID: "app", AccountID: "acct", BaseURL: "http://localhost:8787/"}, AccessPublic, "http://localhost:8787" + publicEvalPath},
		{"unrelated headers", Options{AppID: "app", AccountID: "acct", Headers: http.Header{"X-Trace": []string{"1"}}}, AccessPublic, DefaultBaseURL + publicEvalPath},
		{"auth token", Options{AppID: "app", AccountID: "acct", AuthToken: "token"}, AccessAuthenticated, DefaultBaseURL + appPath + "/evaluate"},
		{"authorization header", Options{AppID: "app", AccountID: "acct", Headers: http.Header{"Authorization": []string{"Bearer x"}}}, AccessAuthenticated, DefaultBaseURL + appPath + "/evaluate"},
		{"empty authorization header", Options{AppID: "app", AccountID: "acct", Headers: http.Header{"Authorization": []string{""}}}, AccessPublic, DefaultBaseURL + publicEvalPath},
		{"blank authorization header", Options{AppID: "app", AccountID: "acct", Headers: http.Header{"authorization": []string{"  "}}}, AccessPublic, DefaultBaseURL + publicEvalPath},
		{"lower-case authorization header", Options{AppID: "app", AccountID: "acct", Headers: http.Header{"authorization": []string{"Bearer x"}}}, AccessAuthenticated, DefaultBaseURL + appPath + "/evaluate"},
		{"headers factory", Options{AppID: "app", AccountID: "acct", HeadersFactory: factory}, AccessAuthenticated, DefaultBaseURL + appPath + "/evaluate"},
		{"endpoint", Options{Endpoint: "https://proxy.example.com/flags/evaluate"}, AccessProxied, "https://proxy.example.com/flags/evaluate"},
		{"endpoint with token", Options{Endpoint: "https://proxy.example.com/flags/evaluate", AuthToken: "token"}, AccessProxied, "https://proxy.example.com/flags/evaluate"},
		{"endpoint on a public route", Options{Endpoint: "https://api.example.com" + publicEvalPath}, AccessProxied, "https://api.example.com" + publicEvalPath},
		{"custom HTTP client", Options{AppID: "app", AccountID: "acct", HTTPClient: &http.Client{}}, AccessProxied, DefaultBaseURL + appPath + "/evaluate"},
		{"custom HTTP client with token", Options{AppID: "app", AccountID: "acct", HTTPClient: &http.Client{}, AuthToken: "token"}, AccessAuthenticated, DefaultBaseURL + appPath + "/evaluate"},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			client, err := NewClient(test.options)
			if err != nil {
				t.Fatal(err)
			}
			if client.Access() != test.access || client.Endpoint() != test.endpoint {
				t.Fatalf("access = %s, endpoint = %s", client.Access(), client.Endpoint())
			}
			if (client.definitionsEndpoint == "") != (test.access == AccessPublic) && strings.HasSuffix(test.endpoint, "/evaluate") {
				t.Fatalf("definitions endpoint = %q", client.definitionsEndpoint)
			}
		})
	}
	if factoryCalls != 0 {
		t.Fatal("a HeadersFactory counts as credentials without being called")
	}

	provider, err := NewClientProvider(ClientProviderOptions{OFREPBaseURL: "https://proxy.example.com/api/flagship"})
	if err != nil {
		t.Fatal(err)
	}
	if got := provider.ChangeDetection(); got.Access != AccessProxied || got.Mode != ChangeDetectionModeNone || got.Since.IsZero() {
		t.Fatalf("status before Init = %#v", got)
	}
	if got := provider.bulkURL(); got != "https://proxy.example.com/api/flagship/ofrep/v1/evaluate/flags" {
		t.Fatalf("OFREPBaseURL must be used as given, got %s", got)
	}
}

func TestEveryOptionCombinationConstructs(t *testing.T) {
	logger := &recordingLogger{}
	access := map[string]ClientProviderOptions{
		"public":        {AppID: "app", AccountID: "acct"},
		"authenticated": {AppID: "app", AccountID: "acct", AuthToken: "token"},
		"proxied":       {OFREPBaseURL: "https://proxy.example.com/api"},
	}
	for name, base := range access {
		for _, detection := range []ChangeDetection{"", ChangeDetectionSSE, ChangeDetectionPolling, ChangeDetectionNone} {
			for _, fallback := range []StreamFallback{"", StreamFallbackPolling, StreamFallbackNone} {
				for _, poll := range []time.Duration{0, time.Second, time.Minute} {
					for _, fallbackPoll := range []time.Duration{0, time.Second, 2 * time.Minute} {
						options := base
						options.ChangeDetection, options.StreamFallback = detection, fallback
						options.PollInterval, options.FallbackPollInterval = poll, fallbackPoll
						options.Logger = logger
						provider, err := NewClientProvider(options)
						if err != nil {
							t.Fatalf("%s %q %q %s %s: %v", name, detection, fallback, poll, fallbackPoll, err)
						}
						if got := provider.ChangeDetection().Access; string(got) != name {
							t.Fatalf("%s: access = %s", name, got)
						}
					}
				}
			}
		}
	}
	for _, options := range []Options{
		{AppID: "app", AccountID: "acct"},
		{AppID: "app", AccountID: "acct", ConfigurationEvents: true},
		{AppID: "app", AccountID: "acct", LocalEvaluation: true},
		{AppID: "app", AccountID: "acct", LocalEvaluation: true, ConfigurationEvents: true, RefreshInterval: time.Minute},
		{AppID: "app", AccountID: "acct", CacheTTL: time.Minute, ConfigurationEvents: true},
	} {
		options.Logger = logger
		provider, err := NewProvider(options)
		if err != nil {
			t.Fatalf("%#v: %v", options, err)
		}
		if got := provider.ChangeDetection(); got.Access != AccessPublic || got.Mode != ChangeDetectionModeNone || got.Reason != reasonNoCredentials {
			t.Fatalf("status = %#v", got)
		}
	}
	if _, err := NewClientProvider(ClientProviderOptions{AppID: "app", AccountID: "acct", StreamFallback: "sometimes"}); err == nil {
		t.Fatal("an unknown StreamFallback must be rejected")
	}
	if _, err := NewClientProvider(ClientProviderOptions{AppID: "app", AccountID: "acct", FallbackPollInterval: -time.Second}); err == nil {
		t.Fatal("a negative FallbackPollInterval must be rejected")
	}
}

func TestPollIntervalsHaveMinimumAndDefaults(t *testing.T) {
	setPollTimings(t, func() { minPollInterval = 5 * time.Second })
	logger := &recordingLogger{}
	build := func(options ClientProviderOptions) *ClientProvider {
		t.Helper()
		options.Logger = logger
		if options.OFREPBaseURL == "" {
			options.AppID, options.AccountID = "app", "acct"
		}
		provider, err := NewClientProvider(options)
		if err != nil {
			t.Fatal(err)
		}
		return provider
	}
	raised := build(ClientProviderOptions{AuthToken: "t", ChangeDetection: ChangeDetectionPolling, PollInterval: time.Second})
	if raised.pollInterval != 5*time.Second || logger.count("WARN", "PollInterval 1s is below the minimum; using 5 s") != 1 {
		t.Fatalf("PollInterval = %s, logs = %v", raised.pollInterval, logger.entries)
	}
	raised = build(ClientProviderOptions{AuthToken: "t", FallbackPollInterval: 4999 * time.Millisecond})
	if raised.fallbackInterval != 5*time.Second || logger.count("WARN", "FallbackPollInterval 4.999s is below the minimum; using 5 s") != 1 {
		t.Fatalf("FallbackPollInterval = %s, logs = %v", raised.fallbackInterval, logger.entries)
	}
	if kept := build(ClientProviderOptions{AuthToken: "t", ChangeDetection: ChangeDetectionPolling, PollInterval: 5 * time.Second, FallbackPollInterval: 2 * time.Minute}); kept.pollInterval != 5*time.Second || kept.fallbackInterval != 2*time.Minute {
		t.Fatalf("intervals = %s, %s", kept.pollInterval, kept.fallbackInterval)
	}
	if logger.count("WARN", "below the minimum") != 2 {
		t.Fatalf("minimum warnings = %v", logger.entries)
	}

	if got := build(ClientProviderOptions{AuthToken: "t"}).fallbackInterval; got != 60*time.Second {
		t.Fatalf("authenticated fallback interval = %s", got)
	}
	if got := build(ClientProviderOptions{OFREPBaseURL: "https://proxy.example.com"}).fallbackInterval; got != 60*time.Second {
		t.Fatalf("proxied fallback interval = %s", got)
	}
	if got := build(ClientProviderOptions{}).fallbackInterval; got != 30*time.Second {
		t.Fatalf("public fallback interval = %s", got)
	}
	// Polling without an interval uses the fallback interval.
	if got := build(ClientProviderOptions{ChangeDetection: ChangeDetectionPolling}).pollInterval; got != 30*time.Second {
		t.Fatalf("public polling interval = %s", got)
	}
	if got := build(ClientProviderOptions{ChangeDetection: ChangeDetectionPolling, FallbackPollInterval: 45 * time.Second}).pollInterval; got != 45*time.Second {
		t.Fatalf("public polling interval = %s", got)
	}
	if got := build(ClientProviderOptions{AuthToken: "t", ChangeDetection: ChangeDetectionPolling}).pollInterval; got != 60*time.Second {
		t.Fatalf("authenticated polling interval = %s", got)
	}
	// A PollInterval set for SSE keeps working as the fallback interval.
	if got := build(ClientProviderOptions{AuthToken: "t", PollInterval: 20 * time.Second}).fallbackInterval; got != 20*time.Second {
		t.Fatalf("fallback interval from PollInterval = %s", got)
	}
	if got := build(ClientProviderOptions{AuthToken: "t", PollInterval: 20 * time.Second, FallbackPollInterval: 90 * time.Second}).fallbackInterval; got != 90*time.Second {
		t.Fatalf("explicit fallback interval = %s", got)
	}
}

// Choosing polling is enough to poll, with or without credentials.
func TestPollingWithoutAnIntervalPolls(t *testing.T) {
	setPollTimings(t, func() {
		minPollInterval, defaultFallbackPollInterval, defaultPublicPollInterval, pollJitter = 0, 10*time.Millisecond, 10*time.Millisecond, noJitter
	})
	for _, token := range []string{"token", ""} {
		t.Run(fmt.Sprintf("credentials=%v", token != ""), func(t *testing.T) {
			var calls atomic.Int32
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				calls.Add(1)
				writeBulk(w, `"e"`, "v", []map[string]any{boolFlag("f", true)}, nil)
			})
			provider := newTestClientProvider(t, ClientProviderOptions{
				AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: token,
				ChangeDetection: ChangeDetectionPolling, Logger: &recordingLogger{},
			})
			if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			if got := provider.ChangeDetection(); got.Mode != ChangeDetectionModePolling || got.Fallback || got.Reason != "" {
				t.Fatalf("status = %#v", got)
			}
			waitFor(t, func() bool { return calls.Load() >= 3 })
		})
	}
}

func TestPollScheduleHelpers(t *testing.T) {
	for range 2000 {
		if got := pollJitter(30 * time.Second); got < 27*time.Second || got > 33*time.Second {
			t.Fatalf("jitter outside ±10%%: %s", got)
		}
	}
	low, high := false, false
	for range 2000 {
		got := pollJitter(30 * time.Second)
		low, high = low || got < 29*time.Second, high || got > 31*time.Second
	}
	if !low || !high {
		t.Fatal("jitter does not spread polls")
	}
	want := []time.Duration{30 * time.Second, time.Minute, 2 * time.Minute, 4 * time.Minute, 5 * time.Minute, 5 * time.Minute}
	for failures, expected := range want {
		if got := pollBackoff(30*time.Second, failures); got != expected {
			t.Fatalf("backoff after %d failures = %s, want %s", failures, got, expected)
		}
	}
	if got := pollBackoff(10*time.Minute, 3); got != 10*time.Minute {
		t.Fatalf("backoff must not undercut the interval: %s", got)
	}
	// While a public app answers 401, polls run at 5× the interval, at least 2 minutes apart.
	for interval, expected := range map[time.Duration]time.Duration{5 * time.Second: 2 * time.Minute, 30 * time.Second: 150 * time.Second, time.Minute: 5 * time.Minute} {
		provider := &ClientProvider{changeDetection: ChangeDetectionSSE, streamFallback: StreamFallbackPolling, fallbackReason: reasonNoCredentials, fallbackInterval: interval, noPublicFlags: true}
		if active, got := provider.pollPlan(); !active || got != expected {
			t.Fatalf("no-public-flags interval for %s = %s (active %t)", interval, got, active)
		}
	}
	if got := formatInterval(60 * time.Second); got != "60 s" {
		t.Fatalf("formatInterval = %q", got)
	}
}

// ── Case 1: no credentials ─────────────────────────────────────────────────

func TestPublicProviderPollsPublicEndpoint(t *testing.T) {
	logger := &recordingLogger{}
	var phase atomic.Int32
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		switch phase.Load() {
		case 0:
			serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", false), boolFlag("other", true)}, nil)
		case 1:
			serveBulk(w, r, `"p2"`, "pv1", []map[string]any{boolFlag("public-flag", true), boolFlag("other", true)}, nil)
		default:
			// Only the version differs: nothing this context evaluates changed.
			serveBulk(w, r, `"p3"`, "pv2", []map[string]any{boolFlag("public-flag", true), boolFlag("other", true)}, nil)
		}
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 30 * time.Millisecond, Logger: logger})
	if got := logger.count("INFO", "No credentials configured: evaluating public flags only, and polling for changes every 30ms instead of streaming. Pass AuthToken to evaluate every flag and stream changes."); got != 1 {
		t.Fatalf("public-mode logs = %d: %v", got, logger.entries)
	}
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	want := ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no credentials"}
	if got := statusOf(provider); got != want {
		t.Fatalf("status = %#v", got)
	}
	if provider.ChangeDetection().Since.IsZero() {
		t.Fatal("status has no Since")
	}

	// Unchanged polls return 304 and fire nothing.
	waitFor(t, func() bool { return len(server.bulk()) >= 4 })
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("events for unchanged polls: %v", seen)
	}

	phase.Store(1)
	event := nextEvent(t, provider, openfeature.ProviderConfigChange)
	if len(event.FlagChanges) != 1 || event.FlagChanges[0] != "public-flag" {
		t.Fatalf("flag changes = %v", event.FlagChanges)
	}
	if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil); !got.Value || got.Reason != openfeature.TargetingMatchReason {
		t.Fatalf("the cache must be updated before the event: %#v", got)
	}

	phase.Store(2)
	waitFor(t, func() bool { snap := provider.snapshot.Load(); return snap != nil && snap.responseETag == `"p3"` })
	time.Sleep(100 * time.Millisecond)
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("expected exactly one change event, then saw %v", seen)
	}

	private := provider.BooleanEvaluation(context.Background(), "private-flag", true, nil)
	if detail := private.ResolutionDetail(); !private.Value || detail.ErrorCode != openfeature.FlagNotFoundCode ||
		detail.ErrorMessage != "Flag not found, or not public. This provider has no credentials, so it can only evaluate public flags." {
		t.Fatalf("private flag = %#v", detail)
	}

	requests := server.bulk()
	for i, request := range requests {
		if request.path != publicBulkPath {
			t.Fatalf("request %d went to %s", i, request.path)
		}
		if request.header.Get("Authorization") != "" || request.header.Get("Flagship-Event-Stream") != "" {
			t.Fatalf("request %d headers = %v", i, request.header)
		}
		if i > 0 && request.header.Get("If-None-Match") == "" {
			t.Fatalf("poll %d is unconditional", i)
		}
	}
	if server.streamAttempts() != 0 {
		t.Fatal("a provider without credentials must not open a stream")
	}
	if logger.count("", "No credentials configured") != 1 || logger.count("WARN", "") != 0 {
		t.Fatalf("logs = %v", logger.entries)
	}
}

func TestPublicProviderWithoutFallbackMakesNoBackgroundRequests(t *testing.T) {
	for name, options := range map[string]ClientProviderOptions{
		"stream fallback none":  {StreamFallback: StreamFallbackNone, FallbackPollInterval: 10 * time.Millisecond},
		"change detection none": {ChangeDetection: ChangeDetectionNone, PollInterval: 10 * time.Millisecond},
	} {
		t.Run(name, func(t *testing.T) {
			logger := &recordingLogger{}
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
			})
			options.AppID, options.AccountID, options.BaseURL, options.Logger = "app", "acct", server.URL, logger
			provider := newTestClientProvider(t, options)
			if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			time.Sleep(150 * time.Millisecond)
			if got := len(server.bulk()); got != 1 || server.bulk()[0].path != publicBulkPath {
				t.Fatalf("requests = %d", got)
			}
			if got := provider.ChangeDetection(); got.Mode != ChangeDetectionModeNone || got.Fallback || got.Access != AccessPublic {
				t.Fatalf("status = %#v", got)
			}
			if logger.count("INFO", "No credentials configured: evaluating public flags only, with no background refresh.") != 1 {
				t.Fatalf("logs = %v", logger.entries)
			}
		})
	}
}

func TestStreamFallbackIsOptIn(t *testing.T) {
	setPollTimings(t, func() {
		defaultFallbackPollInterval, defaultPublicPollInterval = 20*time.Millisecond, 20*time.Millisecond
	})
	interval := 20 * time.Millisecond
	tests := map[string]struct {
		options ClientProviderOptions
		polls   bool
	}{
		"default":                    {ClientProviderOptions{}, false},
		"stream fallback":            {ClientProviderOptions{StreamFallback: StreamFallbackPolling}, true},
		"fallback interval":          {ClientProviderOptions{FallbackPollInterval: interval}, true},
		"poll interval":              {ClientProviderOptions{PollInterval: interval}, true},
		"none wins over an interval": {ClientProviderOptions{StreamFallback: StreamFallbackNone, PollInterval: interval, FallbackPollInterval: interval}, false},
	}
	for name, test := range tests {
		for _, token := range []string{"", "token"} {
			t.Run(fmt.Sprintf("%s, credentials %t", name, token != ""), func(t *testing.T) {
				server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
					serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("flag", true)}, nil)
				})
				options := test.options
				options.AppID, options.AccountID, options.BaseURL, options.AuthToken, options.Logger = "app", "acct", server.URL, token, &recordingLogger{}
				provider := newTestClientProvider(t, options)
				if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
					t.Fatal(err)
				}
				if test.polls {
					waitFor(t, func() bool { return len(server.polls()) >= 2 })
				} else {
					time.Sleep(150 * time.Millisecond)
				}
				status := provider.ChangeDetection()
				if status.Fallback != test.polls || (status.Mode == ChangeDetectionModePolling) != test.polls {
					t.Fatalf("status = %#v", status)
				}
				if requests := len(server.bulk()); !test.polls && requests != 1 {
					t.Fatalf("requests = %d", requests)
				}
			})
		}
	}
}

func TestPublicProviderHonorsRetryAfter(t *testing.T) {
	tests := map[string]struct {
		status  int
		message string
	}{
		"rate limited": {http.StatusTooManyRequests, "Rate limited; retrying in 1 s"},
		"kill switch":  {http.StatusServiceUnavailable, "Public evaluation is disabled for this app; retrying in 1 s"},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			var calls atomic.Int32
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if calls.Add(1) == 2 {
					w.Header().Set("Retry-After", "1")
					w.WriteHeader(test.status)
					return
				}
				serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
			})
			provider := newTestClientProvider(t, ClientProviderOptions{
				AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 20 * time.Millisecond, Retries: 3, RetryDelay: time.Millisecond,
			})
			if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			if event := nextEvent(t, provider, openfeature.ProviderStale); event.Message != test.message {
				t.Fatalf("stale message = %q", event.Message)
			}
			if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil); !got.Value {
				t.Fatal("the cache must keep serving while stale")
			}
			time.Sleep(500 * time.Millisecond)
			if got := calls.Load(); got != 2 {
				t.Fatalf("requests during Retry-After = %d", got)
			}
			nextEvent(t, provider, openfeature.ProviderReady)
			requests := server.bulk()
			if wait := requests[2].at.Sub(requests[1].at); wait < 950*time.Millisecond {
				t.Fatalf("polled %s after a Retry-After of 1 s", wait)
			}
		})
	}
}

func TestPublicProviderBacksOffAfterFailedPolls(t *testing.T) {
	setPollTimings(t, func() { pollJitter, maxPollBackoff = noJitter, 400*time.Millisecond })
	var failing atomic.Bool
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if failing.Load() {
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	failing.Store(true)
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 50 * time.Millisecond, DisableRetries: true})
	failing.Store(false)
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	failing.Store(true)
	nextEvent(t, provider, openfeature.ProviderStale)
	// Init, then failed polls after 50, 100, 200, 400, and 400 ms.
	waitFor(t, func() bool { return len(server.bulk()) >= 6 })
	failing.Store(false)
	nextEvent(t, provider, openfeature.ProviderReady)
	recovered := len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= recovered+2 })

	requests := server.bulk()
	waits := gaps(requests)
	for i, minimum := range []time.Duration{50, 100, 200, 400, 400} {
		if waits[i] < minimum*time.Millisecond*9/10 {
			t.Fatalf("wait %d = %s, want at least %d ms (all: %v)", i, waits[i], minimum, waits)
		}
	}
	// Uncapped, the fifth wait would be 800 ms.
	if waits[4] > 700*time.Millisecond {
		t.Fatalf("backoff exceeded its cap: %v", waits)
	}
	// After a success the wait is the 50 ms interval again, not the 400 ms backoff.
	if last := waits[len(waits)-1]; last > 250*time.Millisecond {
		t.Fatalf("backoff did not reset after a success: %v", waits)
	}
	if seen := drainEvents(provider.EventChannel()); hasEvent(seen, openfeature.ProviderStale) || hasEvent(seen, openfeature.ProviderError) {
		t.Fatalf("events after recovery = %v", seen)
	}
}

func TestPublicProviderBacksOffAfterNetworkErrors(t *testing.T) {
	setPollTimings(t, func() { pollJitter = noJitter })
	var failing atomic.Bool
	var attempts atomic.Int32
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	transport := roundTripFunc(func(r *http.Request) (*http.Response, error) {
		if failing.Load() {
			attempts.Add(1)
			return nil, errors.New("connection refused")
		}
		return http.DefaultTransport.RoundTrip(r)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 20 * time.Millisecond, DisableRetries: true})
	// Swap the transport after construction: a custom HTTPClient option would
	// make the provider proxied.
	provider.client.httpClient = &http.Client{Transport: transport}
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	failing.Store(true)
	nextEvent(t, provider, openfeature.ProviderStale)
	waitFor(t, func() bool { return attempts.Load() >= 3 })
	failing.Store(false)
	nextEvent(t, provider, openfeature.ProviderReady)
	if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil); !got.Value {
		t.Fatal("the cache must survive network errors")
	}
}

func TestPublicProviderWithoutPublicFlagsKeepsPolling(t *testing.T) {
	setPollTimings(t, func() { pollJitter, noPublicFlagsMinInterval = noJitter, 200*time.Millisecond })
	for _, status := range []int{http.StatusUnauthorized, http.StatusForbidden} {
		t.Run(fmt.Sprint(status), func(t *testing.T) {
			var public atomic.Bool
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if !public.Load() {
					w.WriteHeader(status)
					return
				}
				serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
			})
			provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 10 * time.Millisecond})
			err := provider.Init(openfeature.EvaluationContext{})
			if err == nil || err.Error() != "This app has no public flags, or doesn't exist. Mark a flag public, check AccountID and AppID, or pass AuthToken to evaluate private flags." {
				t.Fatalf("init error = %v", err)
			}
			var initErr *openfeature.ProviderInitError
			if errors.As(err, &initErr) {
				t.Fatalf("the error must not be fatal: %#v", initErr)
			}
			got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil)
			if detail := got.ResolutionDetail(); got.Value || detail.ErrorCode != openfeature.FlagNotFoundCode || detail.ErrorMessage != publicFlagNotFoundMessage {
				t.Fatalf("evaluation = %#v", detail)
			}

			// 5× the 10 ms interval is below the floor, so polls are 200 ms apart.
			waitFor(t, func() bool { return len(server.bulk()) >= 4 })
			for i, wait := range gaps(server.bulk()[:4]) {
				if wait < 180*time.Millisecond {
					t.Fatalf("wait %d = %s; polls must slow down while the app answers %d", i, wait, status)
				}
			}
			if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
				t.Fatalf("events while the app has no public flags = %v", seen)
			}

			public.Store(true)
			seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
			if !hasEvent(seen, openfeature.ProviderReady) {
				t.Fatalf("no READY once a flag became public: %v", seen)
			}
			if changed := seen[len(seen)-1].FlagChanges; len(changed) != 1 || changed[0] != "public-flag" {
				t.Fatalf("flag changes = %v", changed)
			}
			if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil); !got.Value {
				t.Fatal("the flag made public was not picked up")
			}
			// Polling returns to the configured interval.
			count := len(server.bulk())
			waitFor(t, func() bool { return len(server.bulk()) >= count+3 })
			waits := gaps(server.bulk())
			if last := waits[len(waits)-1]; last > 150*time.Millisecond {
				t.Fatalf("polling stayed slow after recovery: %v", waits)
			}
		})
	}
}

func TestPublicProviderClearsCacheWhenNoPublicFlagsRemain(t *testing.T) {
	setPollTimings(t, func() { noPublicFlagsMinInterval = 30 * time.Millisecond })
	var gone atomic.Bool
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if gone.Load() {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 10 * time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	gone.Store(true)
	event := nextEvent(t, provider, openfeature.ProviderError)
	if event.Message != "No public flags remain" || event.ErrorCode == openfeature.ProviderFatalCode {
		t.Fatalf("event = %#v", event)
	}
	got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil)
	if detail := got.ResolutionDetail(); got.Value || detail.ErrorCode != openfeature.FlagNotFoundCode {
		t.Fatalf("the cache must be cleared: %#v", detail)
	}
	count := len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= count+2 })
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("repeated 401s must not repeat the event: %v", seen)
	}

	gone.Store(false)
	seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
	if !hasEvent(seen, openfeature.ProviderReady) {
		t.Fatalf("events = %v", seen)
	}
	if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil); !got.Value {
		t.Fatal("the flag was not restored")
	}
}

func TestProviderStopsPollingAfterBadRequestUntilContextChanges(t *testing.T) {
	var bad atomic.Bool
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if bad.Load() {
			w.WriteHeader(http.StatusBadRequest)
			fmt.Fprint(w, `{"errorCode":"INVALID_CONTEXT","errorDetails":"targetingKey must be a string"}`)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 10 * time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	bad.Store(true)
	event := nextEvent(t, provider, openfeature.ProviderError)
	if event.Message != "targetingKey must be a string" || event.ErrorCode == openfeature.ProviderFatalCode {
		t.Fatalf("event = %#v", event)
	}
	count := len(server.bulk())
	time.Sleep(150 * time.Millisecond)
	if got := len(server.bulk()); got != count {
		t.Fatalf("%d polls after a 400", got-count)
	}
	// Polling has stopped, and the status says so.
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModeNone, Reason: "evaluation context rejected"}) {
		t.Fatalf("status after a 400 = %#v", got)
	}

	bad.Store(false)
	if err := provider.Identify(context.Background(), openfeature.NewEvaluationContext("user-2", nil)); err != nil {
		t.Fatal(err)
	}
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no credentials"}) {
		t.Fatalf("status after Identify = %#v", got)
	}
	count = len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= count+2 })
}

func TestStatusReturnsToPollingWhenARefreshSucceedsAfterBadRequest(t *testing.T) {
	var bad atomic.Bool
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if bad.Load() {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 10 * time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	bad.Store(true)
	nextEvent(t, provider, openfeature.ProviderError)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeNone })

	// Resume revalidates even though polling is off; its success turns polling back on.
	bad.Store(false)
	provider.Resume(context.Background())
	nextEvent(t, provider, openfeature.ProviderReady)
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no credentials"}) {
		t.Fatalf("status = %#v", got)
	}
	count := len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= count+2 })
}

// ── Case 2: fallback while streams are unavailable ─────────────────────────

func TestFallbackStartsAtOnceWithoutAdvertisedStream(t *testing.T) {
	logger := &recordingLogger{}
	var advertise, changed atomic.Bool
	opened := make(chan struct{}, 4)
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			opened <- struct{}{}
			holdStream(w, r)
			return
		}
		etag, value := `"e1"`, false
		if changed.Load() {
			etag, value = `"e2"`, true
		}
		var streams []map[string]any
		if advertise.Load() && r.Header.Get("Flagship-Event-Stream") == "sse" {
			streams = streamDescriptor(server, 1)
		}
		serveBulk(w, r, etag, "v1", []map[string]any{boolFlag("private-flag", value)}, streams)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 30 * time.Millisecond, Logger: logger,
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no event stream advertised"}
	if got := statusOf(provider); got != want {
		t.Fatalf("status = %#v", got)
	}
	since := provider.ChangeDetection().Since
	if logger.count("WARN", "Real-time updates are unavailable (no event stream advertised). Polling every 30ms until they resume.") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}

	changed.Store(true)
	event := nextEvent(t, provider, openfeature.ProviderConfigChange)
	if len(event.FlagChanges) != 1 || event.FlagChanges[0] != "private-flag" {
		t.Fatalf("flag changes = %v", event.FlagChanges)
	}
	if got := provider.BooleanEvaluation(context.Background(), "private-flag", false, nil); !got.Value {
		t.Fatal("the cache must be updated before the event")
	}

	// A poll whose response advertises a stream connects it, and polling stops.
	advertise.Store(true)
	select {
	case <-opened:
	case <-time.After(3 * time.Second):
		t.Fatal("the stream advertised by a poll was not opened")
	}
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
	if got := provider.ChangeDetection(); got.Fallback || got.Reason != "" || !got.Since.After(since) {
		t.Fatalf("status = %#v", got)
	}
	settled := len(server.bulk())
	time.Sleep(150 * time.Millisecond)
	if got := len(server.bulk()); got != settled {
		t.Fatalf("%d polls after the stream opened", got-settled)
	}

	for i, request := range server.bulk() {
		if request.path != authBulkPath || request.header.Get("Authorization") != "Bearer token" {
			t.Fatalf("request %d: %s %v", i, request.path, request.header)
		}
		if i > 0 && (request.header.Get("If-None-Match") == "" || request.header.Get("Flagship-Event-Stream") != "sse") {
			t.Fatalf("poll %d must revalidate and ask for a stream: %v", i, request.header)
		}
	}
	if logger.count("WARN", "") != 1 || logger.count("INFO", "Real-time updates resumed.") != 1 || logger.count("", "No credentials") != 0 {
		t.Fatalf("logs = %v", logger.entries)
	}
}

func TestFallbackStartsAtOnceWhenStreamIsFull(t *testing.T) {
	// The first reconnect would come after at least 5 s: only the fallback
	// can act sooner.
	setHintTimings(t, 10*time.Second, time.Second)
	logger := &recordingLogger{}
	var full, changed atomic.Bool
	full.Store(true)
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			if full.Load() {
				w.WriteHeader(http.StatusTooManyRequests)
				return
			}
			holdStream(w, r)
			return
		}
		etag, value := `"e1"`, false
		if changed.Load() {
			etag, value = `"e2"`, true
		}
		var streams []map[string]any
		if r.Header.Get("Flagship-Event-Stream") == "sse" && (!full.Load() || r.Header.Get("If-None-Match") == "") {
			streams = streamDescriptor(server, 1)
		}
		serveBulk(w, r, etag, "v1", []map[string]any{boolFlag("private-flag", value)}, streams)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 30 * time.Millisecond, Logger: logger,
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return provider.ChangeDetection().Fallback })
	want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "stream capacity reached"}
	if got := statusOf(provider); got != want {
		t.Fatalf("status = %#v", got)
	}
	if got := server.streamAttempts(); got != 1 {
		t.Fatalf("fallback started after %d stream attempts", got)
	}
	if logger.count("WARN", "Real-time updates are unavailable (stream capacity reached). Polling every 30ms until they resume.") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}

	changed.Store(true)
	nextEvent(t, provider, openfeature.ProviderConfigChange)
	if got := provider.BooleanEvaluation(context.Background(), "private-flag", false, nil); !got.Value {
		t.Fatal("the fallback poll did not apply the change")
	}

	// Capacity returns: the next poll's descriptor is used at once, without
	// waiting for the stream's own reconnect backoff.
	full.Store(false)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
	settled := len(server.polls())
	time.Sleep(150 * time.Millisecond)
	if got := len(server.polls()); got != settled {
		t.Fatalf("%d polls after the stream opened", got-settled)
	}
	if logger.count("INFO", "Real-time updates resumed.") != 1 || logger.count("WARN", "") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}
	for _, request := range server.bulk() {
		if request.path != authBulkPath {
			t.Fatalf("request went to %s", request.path)
		}
	}
}

func TestFallbackStartsAfterSecondConsecutiveStreamFailure(t *testing.T) {
	for name, fail := range map[string]func(w http.ResponseWriter){
		"503": func(w http.ResponseWriter) { w.WriteHeader(http.StatusServiceUnavailable) },
		"network error": func(w http.ResponseWriter) {
			if connection, _, err := w.(http.Hijacker).Hijack(); err == nil {
				connection.Close()
			}
		},
	} {
		t.Run(name, func(t *testing.T) {
			setHintTimings(t, 20*time.Millisecond, time.Second)
			logger := &recordingLogger{}
			var blocked, changed atomic.Bool
			blocked.Store(true)
			var attempts atomic.Int32
			var provider atomic.Pointer[ClientProvider]
			var fallbackBeforeSecondFailure atomic.Bool
			var tickets atomic.Int32
			var server *apiServer
			server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path == streamPath {
					if !blocked.Load() {
						holdStream(w, r)
						return
					}
					if attempts.Add(1) == 2 && provider.Load().ChangeDetection().Fallback {
						fallbackBeforeSecondFailure.Store(true)
					}
					fail(w)
					return
				}
				etag, value := `"e1"`, false
				if changed.Load() {
					etag, value = `"e2"`, true
				}
				var streams []map[string]any
				if r.Header.Get("Flagship-Event-Stream") == "sse" && r.Header.Get("If-None-Match") == "" {
					streams = streamDescriptor(server, int(tickets.Add(1)))
				}
				serveBulk(w, r, etag, "v1", []map[string]any{boolFlag("private-flag", value)}, streams)
			})
			created := newTestClientProvider(t, ClientProviderOptions{
				AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 30 * time.Millisecond, Logger: logger,
			})
			provider.Store(created)
			if err := created.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			if got := statusOf(created); got.Mode != ChangeDetectionModeStream || got.Fallback {
				t.Fatalf("status before any failure = %#v", got)
			}
			waitFor(t, func() bool { return created.ChangeDetection().Fallback })
			want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "stream unavailable"}
			if got := statusOf(created); got != want {
				t.Fatalf("status = %#v", got)
			}
			if attempts.Load() < 2 || fallbackBeforeSecondFailure.Load() {
				t.Fatalf("fallback must wait for the second consecutive failure (attempts = %d)", attempts.Load())
			}
			waitFor(t, func() bool { return len(server.polls()) >= 2 })

			changed.Store(true)
			event := nextEvent(t, created, openfeature.ProviderConfigChange)
			if len(event.FlagChanges) != 1 || event.FlagChanges[0] != "private-flag" {
				t.Fatalf("flag changes = %v", event.FlagChanges)
			}

			// Streams come back: polling stops and the recovery is logged once.
			blocked.Store(false)
			waitFor(t, func() bool { return created.ChangeDetection().Mode == ChangeDetectionModeStream })
			settled := len(server.polls())
			time.Sleep(150 * time.Millisecond)
			if got := len(server.polls()); got != settled {
				t.Fatalf("%d polls after the stream opened", got-settled)
			}
			if logger.count("WARN", "Real-time updates are unavailable (stream unavailable). Polling every 30ms until they resume.") != 1 ||
				logger.count("WARN", "") != 1 || logger.count("INFO", "Real-time updates resumed.") != 1 {
				t.Fatalf("logs = %v", logger.entries)
			}
			for _, request := range server.bulk() {
				if request.path != authBulkPath || request.header.Get("Authorization") != "Bearer token" {
					t.Fatalf("request during fallback: %s %v", request.path, request.header)
				}
			}
		})
	}
}

func TestDroppedStreamThatReconnectsNeverPolls(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, time.Second)
	logger := &recordingLogger{}
	var tickets atomic.Int32
	reconnected := make(chan struct{}, 1)
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, ": connected\n\n")
			w.(http.Flusher).Flush()
			if r.URL.Query().Get("ticket") == "1" {
				// Stay up briefly, then drop.
				time.Sleep(30 * time.Millisecond)
				return
			}
			reconnected <- struct{}{}
			<-r.Context().Done()
			return
		}
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", true)}, streamDescriptor(server, int(tickets.Add(1))))
	})
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 10 * time.Millisecond, Logger: logger,
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	select {
	case <-reconnected:
	case <-time.After(3 * time.Second):
		t.Fatal("the stream did not reconnect")
	}
	time.Sleep(150 * time.Millisecond)
	if got := len(server.polls()); got != 0 {
		t.Fatalf("%d polls for a stream that reconnected at once", got)
	}
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeStream}) {
		t.Fatalf("status = %#v", got)
	}
	if logger.count("", "Real-time updates") != 0 {
		t.Fatalf("logs = %v", logger.entries)
	}
}

func TestStreamFallbackNoneWaitsForStreams(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, time.Second)
	logger := &recordingLogger{}
	var blocked atomic.Bool
	blocked.Store(true)
	var tickets atomic.Int32
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			if blocked.Load() {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
			holdStream(w, r)
			return
		}
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", true)}, streamDescriptor(server, int(tickets.Add(1))))
	})
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token",
		StreamFallback: StreamFallbackNone, FallbackPollInterval: 10 * time.Millisecond, Logger: logger,
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return provider.ChangeDetection().Reason != "" })
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone, Reason: "stream unavailable"}) {
		t.Fatalf("status = %#v", got)
	}
	time.Sleep(150 * time.Millisecond)
	if got := len(server.polls()); got != 0 {
		t.Fatalf("%d polls with StreamFallbackNone", got)
	}
	if server.streamAttempts() < 3 {
		t.Fatal("the stream must keep reconnecting")
	}
	if logger.count("WARN", "Real-time updates are unavailable (stream unavailable). Waiting for them to resume without polling.") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}
	blocked.Store(false)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
	if logger.count("INFO", "Real-time updates resumed.") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}

	// With no stream advertised at all, the provider also only waits.
	idle := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		serveBulk(w, r, `"e1"`, "v1", nil, nil)
	})
	waiting := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: idle.URL, AuthToken: "token",
		StreamFallback: StreamFallbackNone, FallbackPollInterval: 10 * time.Millisecond, Logger: &recordingLogger{},
	})
	if err := waiting.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	time.Sleep(150 * time.Millisecond)
	if got := len(idle.bulk()); got != 1 {
		t.Fatalf("requests without a stream = %d", got)
	}
	if got := statusOf(waiting); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone, Reason: "no event stream advertised"}) {
		t.Fatalf("status = %#v", got)
	}
}

func TestFallbackPollFailures(t *testing.T) {
	t.Run("transient failures are stale and recover", func(t *testing.T) {
		setPollTimings(t, func() { pollJitter = noJitter })
		var failing atomic.Bool
		server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
			if failing.Load() {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
			serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", true)}, nil)
		})
		provider := newTestClientProvider(t, ClientProviderOptions{
			AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond, DisableRetries: true, Logger: &recordingLogger{},
		})
		if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
			t.Fatal(err)
		}
		failing.Store(true)
		nextEvent(t, provider, openfeature.ProviderStale)
		before := len(server.bulk())
		waitFor(t, func() bool { return len(server.bulk()) >= before+2 })
		waits := gaps(server.bulk())
		if last := waits[len(waits)-1]; last < 36*time.Millisecond {
			t.Fatalf("failed fallback polls must back off: %v", waits)
		}
		failing.Store(false)
		nextEvent(t, provider, openfeature.ProviderReady)
		if got := provider.BooleanEvaluation(context.Background(), "private-flag", false, nil); !got.Value {
			t.Fatal("the cache must keep serving")
		}
	})
	t.Run("retry-after is honoured", func(t *testing.T) {
		var calls atomic.Int32
		server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
			if calls.Add(1) == 2 {
				w.Header().Set("Retry-After", "1")
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
			serveBulk(w, r, `"e1"`, "v1", nil, nil)
		})
		provider := newTestClientProvider(t, ClientProviderOptions{
			AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond, Logger: &recordingLogger{},
		})
		if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
			t.Fatal(err)
		}
		if event := nextEvent(t, provider, openfeature.ProviderStale); event.Message != "Service unavailable; retrying in 1 s" {
			t.Fatalf("stale message = %q", event.Message)
		}
		nextEvent(t, provider, openfeature.ProviderReady)
		requests := server.bulk()
		if wait := requests[2].at.Sub(requests[1].at); wait < 950*time.Millisecond {
			t.Fatalf("polled %s after a Retry-After of 1 s", wait)
		}
	})
	for _, status := range []int{http.StatusUnauthorized, http.StatusForbidden} {
		t.Run(fmt.Sprintf("%d is fatal with credentials", status), func(t *testing.T) {
			var rejected atomic.Bool
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if rejected.Load() {
					w.WriteHeader(status)
					return
				}
				serveBulk(w, r, `"e1"`, "v1", nil, nil)
			})
			provider := newTestClientProvider(t, ClientProviderOptions{
				AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond, Logger: &recordingLogger{},
			})
			if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			rejected.Store(true)
			if event := nextEvent(t, provider, openfeature.ProviderError); event.ErrorCode != openfeature.ProviderFatalCode {
				t.Fatalf("event = %#v", event)
			}
			count := len(server.bulk())
			time.Sleep(100 * time.Millisecond)
			if len(server.bulk()) != count {
				t.Fatal("polling must stop after a fatal error")
			}
			if got := statusOf(provider); got.Mode != ChangeDetectionModeNone || got.Fallback {
				t.Fatalf("status = %#v", got)
			}
		})
	}
}

// ── Case 3: polling instead of streams ─────────────────────────────────────

func TestPollingChangeDetectionUsesCredentialsToPickTheEndpoint(t *testing.T) {
	tests := map[string]struct {
		token string
		path  string
		want  ChangeDetectionStatus
	}{
		"with credentials":    {"token", authBulkPath, ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling}},
		"without credentials": {"", publicBulkPath, ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModePolling}},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			var changed atomic.Bool
			var server *apiServer
			server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path == streamPath {
					holdStream(w, r)
					return
				}
				etag, value := `"e1"`, false
				if changed.Load() {
					etag, value = `"e2"`, true
				}
				var streams []map[string]any
				if r.Header.Get("Flagship-Event-Stream") != "" {
					streams = streamDescriptor(server, 1)
				}
				serveBulk(w, r, etag, "v1", []map[string]any{boolFlag("flag", value)}, streams)
			})
			provider := newTestClientProvider(t, ClientProviderOptions{
				AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: test.token,
				ChangeDetection: ChangeDetectionPolling, PollInterval: 30 * time.Millisecond, StreamFallback: StreamFallbackNone, Logger: &recordingLogger{},
			})
			if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			if got := statusOf(provider); got != test.want {
				t.Fatalf("status = %#v", got)
			}
			waitFor(t, func() bool { return len(server.polls()) >= 2 })
			changed.Store(true)
			event := nextEvent(t, provider, openfeature.ProviderConfigChange)
			if len(event.FlagChanges) != 1 || event.FlagChanges[0] != "flag" {
				t.Fatalf("flag changes = %v", event.FlagChanges)
			}
			for _, request := range server.bulk() {
				if request.path != test.path || request.header.Get("Flagship-Event-Stream") != "" {
					t.Fatalf("request: %s %v", request.path, request.header)
				}
				if got := request.header.Get("Authorization"); (got != "") != (test.token != "") {
					t.Fatalf("Authorization = %q", got)
				}
			}
			if server.streamAttempts() != 0 {
				t.Fatal("ChangeDetectionPolling must never open a stream")
			}
		})
	}
}

func TestServerProviderWithoutCredentialsUsesPublicEvaluate(t *testing.T) {
	logger := &recordingLogger{}
	var noPublicFlags atomic.Bool
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path != publicEvalPath:
			t.Errorf("unexpected request to %s", r.URL.Path)
			w.WriteHeader(http.StatusInternalServerError)
		case noPublicFlags.Load():
			w.WriteHeader(http.StatusUnauthorized)
		case r.URL.Query().Get("flagKey") == "public-flag":
			writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
		default:
			// The public route gives a private flag, a missing flag, and an
			// app with no public flags the same answer.
			w.WriteHeader(http.StatusUnauthorized)
			fmt.Fprint(w, `{"success":false,"error":"Unauthorized"}`)
		}
	})
	// Local evaluation and configuration events need credentials. Without
	// them the options still construct, and evaluation uses the public endpoint.
	for name, options := range map[string]Options{
		"default":              {},
		"local evaluation":     {LocalEvaluation: true, RefreshInterval: 10 * time.Millisecond},
		"configuration events": {ConfigurationEvents: true},
	} {
		t.Run(name, func(t *testing.T) {
			options.AppID, options.AccountID, options.BaseURL, options.Logger, options.DisableRetries = "app", "acct", server.URL, logger, true
			provider, err := NewProvider(options)
			if err != nil {
				t.Fatal(err)
			}
			if err := provider.InitWithContext(context.Background(), openfeature.NewTargetlessEvaluationContext(nil)); err != nil {
				t.Fatal(err)
			}
			defer provider.Shutdown()
			before := len(server.bulk())
			time.Sleep(50 * time.Millisecond)
			if got := len(server.bulk()); got != before {
				t.Fatalf("%d background requests", got-before)
			}
			flat := openfeature.FlattenedContext{openfeature.TargetingKey: "user-1"}
			if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, flat); !got.Value || got.Reason != openfeature.TargetingMatchReason {
				t.Fatalf("public flag = %#v", got)
			}
			private := provider.BooleanEvaluation(context.Background(), "private-flag", true, flat)
			if detail := private.ResolutionDetail(); !private.Value || detail.ErrorCode != openfeature.FlagNotFoundCode || detail.ErrorMessage != publicFlagNotFoundMessage {
				t.Fatalf("private flag = %#v", detail)
			}
			if got := provider.ChangeDetection(); got.Access != AccessPublic || got.Mode != ChangeDetectionModeNone || got.Fallback || got.Reason != "no credentials" || got.Since.IsZero() {
				t.Fatalf("status = %#v", got)
			}
		})
	}
	for _, request := range server.bulk() {
		if request.header.Get("Authorization") != "" || request.header.Get("Flagship-Event-Stream") != "" {
			t.Fatalf("headers = %v", request.header)
		}
	}
	if logger.count("INFO", "No credentials configured: evaluating public flags only. Pass AuthToken to evaluate every flag.") != 3 ||
		logger.count("WARN", "LocalEvaluation needs credentials") != 1 || logger.count("WARN", "ConfigurationEvents needs credentials") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}

	noPublicFlags.Store(true)
	provider, err := NewProvider(Options{AppID: "app", AccountID: "acct", BaseURL: server.URL, Logger: logger, DisableRetries: true})
	if err != nil {
		t.Fatal(err)
	}
	got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil)
	if detail := got.ResolutionDetail(); got.Value || detail.ErrorCode != openfeature.FlagNotFoundCode || detail.ErrorMessage != publicFlagNotFoundMessage {
		t.Fatalf("app without public flags = %#v", detail)
	}
}

func TestServerProviderWithoutCredentialsDoesNotRetryRefusals(t *testing.T) {
	var status atomic.Int32
	var retryAfter atomic.Value
	retryAfter.Store("")
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if code := int(status.Load()); code != 0 {
			if value := retryAfter.Load().(string); value != "" {
				w.Header().Set("Retry-After", value)
			}
			w.WriteHeader(code)
			return
		}
		writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
	})
	// Retries are on: a refusal from the public endpoint must not use them.
	provider, err := NewProvider(Options{AppID: "app", AccountID: "acct", BaseURL: server.URL, Logger: &recordingLogger{}, Retries: 3, RetryDelay: time.Millisecond})
	if err != nil {
		t.Fatal(err)
	}
	evaluate := func() openfeature.ResolutionDetail {
		return provider.BooleanEvaluation(context.Background(), "flag", false, nil).ResolutionDetail()
	}
	requests := func() int { return len(server.bulk()) }

	// A private or missing flag: FLAG_NOT_FOUND, one request.
	status.Store(http.StatusUnauthorized)
	if detail := evaluate(); detail.ErrorCode != openfeature.FlagNotFoundCode || detail.ErrorMessage != publicFlagNotFoundMessage {
		t.Fatalf("401 = %#v", detail)
	}
	if got := requests(); got != 1 {
		t.Fatalf("a 401 took %d requests", got)
	}

	// A 503 without Retry-After is not retried within the evaluation, and
	// the next evaluation asks again.
	status.Store(http.StatusServiceUnavailable)
	if detail := evaluate(); detail.ErrorCode != openfeature.GeneralCode {
		t.Fatalf("503 = %#v", detail)
	}
	if got := requests(); got != 2 {
		t.Fatalf("a 503 took %d requests", got-1)
	}

	// A 429 with Retry-After is not retried, and evaluations wait it out
	// without sending anything.
	for _, code := range []int{http.StatusTooManyRequests, http.StatusServiceUnavailable} {
		before := requests()
		status.Store(int32(code))
		retryAfter.Store("1")
		if detail := evaluate(); detail.ErrorCode != openfeature.GeneralCode {
			t.Fatalf("%d = %#v", code, detail)
		}
		status.Store(0)
		for range 3 {
			if detail := evaluate(); detail.ErrorCode != openfeature.GeneralCode || !strings.Contains(detail.ErrorMessage, "retrying in 1 s") {
				t.Fatalf("evaluation during Retry-After = %#v", detail)
			}
		}
		if got := requests(); got != before+1 {
			t.Fatalf("%d requests for a %d with Retry-After", got-before, code)
		}
		time.Sleep(1050 * time.Millisecond)
		if got := provider.BooleanEvaluation(context.Background(), "flag", false, nil); !got.Value {
			t.Fatalf("evaluation after Retry-After = %#v", got.ResolutionDetail())
		}
		if got := requests(); got != before+2 {
			t.Fatalf("%d requests after Retry-After elapsed", got-before)
		}
	}

	// With credentials the single-flag endpoint is unaffected: failures are retried.
	status.Store(http.StatusServiceUnavailable)
	retryAfter.Store("")
	authenticated, err := NewProvider(Options{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Retries: 2, RetryDelay: time.Millisecond})
	if err != nil {
		t.Fatal(err)
	}
	before := requests()
	authenticated.BooleanEvaluation(context.Background(), "flag", false, nil)
	if got := requests(); got != before+3 {
		t.Fatalf("authenticated 503 took %d requests", got-before)
	}
}

func TestServerProviderReportsChangeDetection(t *testing.T) {
	status := func(options Options) ChangeDetectionStatus {
		t.Helper()
		options.Logger = &recordingLogger{}
		provider, err := NewProvider(options)
		if err != nil {
			t.Fatal(err)
		}
		got := provider.ChangeDetection()
		if got.Since.IsZero() {
			t.Fatal("status has no Since")
		}
		got.Since = time.Time{}
		return got
	}
	if got := status(Options{AppID: "app", AccountID: "acct", AuthToken: "t"}); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone}) {
		t.Fatalf("HTTP evaluation = %#v", got)
	}
	if got := status(Options{AppID: "app", AccountID: "acct", AuthToken: "t", LocalEvaluation: true}); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling}) {
		t.Fatalf("local evaluation = %#v", got)
	}
	if got := status(Options{Endpoint: "https://proxy.example.com/evaluate", AccountID: "acct", LocalEvaluation: true, ConfigurationEvents: true}); got != (ChangeDetectionStatus{Access: AccessProxied, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "stream unavailable"}) {
		t.Fatalf("local evaluation waiting for a stream = %#v", got)
	}

	// A connected stream is reported, and losing it is too.
	fastHintRetries(t)
	drop := make(chan struct{})
	server := newHintServer(t, true, func(w http.ResponseWriter, r *http.Request, ticket int) {
		select {
		case <-drop:
		case <-r.Context().Done():
		}
	})
	close(server.release)
	provider := server.provider(t)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
	if got := provider.ChangeDetection(); got.Access != AccessProxied || got.Fallback || got.Reason != "" {
		t.Fatalf("status = %#v", got)
	}
	close(drop)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModePolling })
}

// ── Case 4: through a proxy ────────────────────────────────────────────────

func TestProxiedProviderBehavesAsAuthenticated(t *testing.T) {
	const proxyBulkPath = "/api/flagship/ofrep/v1/evaluate/flags"
	t.Run("streams when the proxy forwards discovery", func(t *testing.T) {
		logger := &recordingLogger{}
		publish := make(chan struct{})
		var server *apiServer
		server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == streamPath {
				w.Header().Set("Content-Type", "text/event-stream")
				fmt.Fprint(w, ": connected\n\n")
				w.(http.Flusher).Flush()
				select {
				case <-publish:
					sseHint(w, "v2")
				case <-r.Context().Done():
				}
				<-r.Context().Done()
				return
			}
			if r.URL.Query().Get("flagConfigEtag") == "v2" {
				writeBulk(w, `"e2"`, "v2", []map[string]any{boolFlag("private-flag", true)}, nil)
				return
			}
			var streams []map[string]any
			if r.Header.Get("Flagship-Event-Stream") == "sse" {
				streams = streamDescriptor(server, 1)
			}
			serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", false)}, streams)
		})
		provider := newTestClientProvider(t, ClientProviderOptions{OFREPBaseURL: server.URL + "/api/flagship", FallbackPollInterval: 20 * time.Millisecond, Logger: logger})
		if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
			t.Fatal(err)
		}
		waitFor(t, func() bool { return provider.session != nil && provider.session.connected.Load() })
		if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessProxied, Mode: ChangeDetectionModeStream}) {
			t.Fatalf("status = %#v", got)
		}
		close(publish)
		nextEvent(t, provider, openfeature.ProviderConfigChange)
		if got := provider.BooleanEvaluation(context.Background(), "private-flag", false, nil); !got.Value {
			t.Fatal("the change was not applied")
		}
		time.Sleep(100 * time.Millisecond)
		requests := server.bulk()
		if len(requests) != 2 || requests[0].header.Get("Flagship-Event-Stream") != "sse" || requests[1].query.Get("flagConfigEtag") != "v2" {
			t.Fatalf("requests = %d", len(requests))
		}
		for _, request := range requests {
			if request.path != proxyBulkPath || request.header.Get("Authorization") != "" {
				t.Fatalf("request: %s %v", request.path, request.header)
			}
		}
		if len(logger.entries) != 0 {
			t.Fatalf("logs = %v", logger.entries)
		}
	})

	t.Run("polls when the proxy drops discovery", func(t *testing.T) {
		setPollTimings(t, func() { defaultFallbackPollInterval = 30 * time.Millisecond })
		logger := &recordingLogger{}
		var changed atomic.Bool
		server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
			etag, value := `"e1"`, false
			if changed.Load() {
				etag, value = `"e2"`, true
			}
			serveBulk(w, r, etag, "v1", []map[string]any{boolFlag("private-flag", value)}, nil)
		})
		provider := newTestClientProvider(t, ClientProviderOptions{OFREPBaseURL: server.URL + "/api/flagship", StreamFallback: StreamFallbackPolling, Logger: logger})
		if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
			t.Fatal(err)
		}
		want := ChangeDetectionStatus{Access: AccessProxied, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no event stream advertised"}
		if got := statusOf(provider); got != want {
			t.Fatalf("status = %#v", got)
		}
		waitFor(t, func() bool { return len(server.polls()) >= 3 })
		changed.Store(true)
		nextEvent(t, provider, openfeature.ProviderConfigChange)
		message := "The server advertised no event stream, so changes are polled every 30ms. If requests go through a proxy, forward the Flagship-Event-Stream and Origin headers and return the body unchanged."
		if logger.count("WARN", message) != 1 || len(logger.entries) != 1 {
			t.Fatalf("logs = %v", logger.entries)
		}
		for _, request := range server.bulk() {
			if request.path != proxyBulkPath {
				t.Fatalf("request went to %s", request.path)
			}
		}
	})

	t.Run("polls through the proxy while streams are blocked", func(t *testing.T) {
		setHintTimings(t, 20*time.Millisecond, time.Second)
		logger := &recordingLogger{}
		var tickets atomic.Int32
		var server *apiServer
		server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == streamPath {
				w.WriteHeader(http.StatusServiceUnavailable)
				return
			}
			var streams []map[string]any
			if r.Header.Get("If-None-Match") == "" {
				streams = streamDescriptor(server, int(tickets.Add(1)))
			}
			serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", true)}, streams)
		})
		provider := newTestClientProvider(t, ClientProviderOptions{Endpoint: server.URL + "/api/flagship/evaluate", FallbackPollInterval: 20 * time.Millisecond, Logger: logger})
		if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
			t.Fatal(err)
		}
		waitFor(t, func() bool { return len(server.polls()) >= 3 })
		want := ChangeDetectionStatus{Access: AccessProxied, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "stream unavailable"}
		if got := statusOf(provider); got != want {
			t.Fatalf("status = %#v", got)
		}
		for _, request := range server.bulk() {
			if request.path != proxyBulkPath {
				t.Fatalf("request went to %s", request.path)
			}
		}
		if logger.count("", "No credentials") != 0 || logger.count("WARN", "Real-time updates are unavailable (stream unavailable)") != 1 {
			t.Fatalf("logs = %v", logger.entries)
		}
	})
}
