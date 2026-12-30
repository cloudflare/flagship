package flagship

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

const definitionsPath = "/definitions"

func setStableDuration(t *testing.T, duration time.Duration) {
	t.Helper()
	previous := streamStableDuration
	streamStableDuration = duration
	t.Cleanup(func() { streamStableDuration = previous })
}

// serveDefinitions writes one enabled flag, "f", with the given value.
func serveDefinitions(w http.ResponseWriter, r *http.Request, version string, value bool, stream string) {
	w.Header().Set("ETag", version)
	if r.Header.Get("If-None-Match") == version {
		w.WriteHeader(http.StatusNotModified)
		return
	}
	payload := map[string]any{
		"flags": map[string]any{"f": map[string]any{
			"key": "f", "enabled": true, "default_variation": "on", "variations": map[string]any{"on": value}, "rules": []any{},
		}},
		"metadata": map[string]any{"version": version},
	}
	if stream != "" && r.Header.Get("Flagship-Event-Stream") == "sse" {
		payload["eventStreams"] = []map[string]string{{"type": "sse", "url": stream}}
	}
	_ = json.NewEncoder(w).Encode(payload)
}

func startServerProvider(t *testing.T, options Options) *ServerProvider {
	t.Helper()
	options.AccountID, options.AuthToken, options.DisableRetries = "acct", "token", true
	provider, err := NewProvider(options)
	if err != nil {
		t.Fatal(err)
	}
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(provider.Shutdown)
	return provider
}

// eventTypes drains the event channel for the given time.
func eventTypes(events <-chan openfeature.Event, during time.Duration) []openfeature.EventType {
	var types []openfeature.EventType
	timeout := time.After(during)
	for {
		select {
		case event := <-events:
			types = append(types, event.EventType)
		case <-timeout:
			return types
		}
	}
}

func countEvents(types []openfeature.EventType, want openfeature.EventType) int {
	n := 0
	for _, eventType := range types {
		if eventType == want {
			n++
		}
	}
	return n
}

// ── Local evaluation keeps the last good definitions ───────────────────────

func TestDefinitionsRefusalKeepsLastGoodSnapshot(t *testing.T) {
	for _, status := range []int{http.StatusUnauthorized, http.StatusForbidden, http.StatusNotFound} {
		t.Run(fmt.Sprint(status), func(t *testing.T) {
			var refused atomic.Bool
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if refused.Load() {
					w.WriteHeader(status)
					return
				}
				serveDefinitions(w, r, "v1", true, "")
			})
			provider := startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", LocalEvaluation: true, RefreshInterval: 10 * time.Millisecond})
			refused.Store(true)
			seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderStale)
			count := len(server.bulk())
			waitFor(t, func() bool { return len(server.bulk()) >= count+3 })
			if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
				t.Fatalf("evaluation = %#v", got.ResolutionDetail())
			}
			if seen = append(seen, drainEvents(provider.EventChannel())...); len(seen) != 1 {
				t.Fatalf("events = %v", seen)
			}
			refused.Store(false)
			nextServerEvent(t, provider, openfeature.ProviderReady)
		})
	}
}

func nextServerEvent(t *testing.T, provider *ServerProvider, want openfeature.EventType) openfeature.Event {
	t.Helper()
	seen := eventsUntil(t, provider.EventChannel(), want)
	return seen[len(seen)-1]
}

func TestRefusedStreamURLKeepsLastGoodSnapshot(t *testing.T) {
	for _, status := range []int{http.StatusUnauthorized, http.StatusForbidden} {
		t.Run(fmt.Sprint(status), func(t *testing.T) {
			setHintTimings(t, 5*time.Millisecond, 5*time.Millisecond, 5*time.Millisecond)
			var refused atomic.Bool
			refused.Store(true)
			var server *apiServer
			server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path == streamPath {
					if refused.Load() {
						w.WriteHeader(status)
						return
					}
					holdStream(w, r)
					return
				}
				serveDefinitions(w, r, "v1", true, server.URL+streamPath)
			})
			provider := startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", LocalEvaluation: true, ConfigurationEvents: true, RefreshInterval: time.Hour})
			waitFor(t, func() bool { return server.streamAttempts() >= 3 })
			if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
				t.Fatalf("evaluation = %#v", got.ResolutionDetail())
			}
			if seen := drainEvents(provider.EventChannel()); len(seen) != 1 || seen[0].EventType != openfeature.ProviderStale {
				t.Fatalf("events = %v", seen)
			}
			refused.Store(false)
			nextServerEvent(t, provider, openfeature.ProviderReady)
		})
	}
}

func TestDefinitionsPollsDoNotFlapWhileNoStreamIsAdvertised(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) { serveDefinitions(w, r, "v1", true, "") })
	provider := startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", LocalEvaluation: true, ConfigurationEvents: true, RefreshInterval: 15 * time.Millisecond})
	types := eventTypes(provider.EventChannel(), 400*time.Millisecond)
	// The outage is reported once, and the polls that replace the stream end it.
	if len(types) != 2 || types[0] != openfeature.ProviderStale || types[1] != openfeature.ProviderReady {
		t.Fatalf("events = %v", types)
	}
}

func TestDefinitionsPollIsNotReadyWhileAHintIsPending(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, 20*time.Millisecond)
	var confirmed atomic.Bool
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == streamPath:
			w.Header().Set("Content-Type", "text/event-stream")
			sseHint(w, "v2")
			<-r.Context().Done()
		case confirmed.Load():
			serveDefinitions(w, r, "v2", true, server.URL+streamPath)
		case r.URL.Query().Get("flagConfigEtag") == "v2":
			w.WriteHeader(http.StatusServiceUnavailable)
		default:
			serveDefinitions(w, r, "v1", false, server.URL+streamPath)
		}
	})
	provider := startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", LocalEvaluation: true, ConfigurationEvents: true, RefreshInterval: 10 * time.Millisecond})
	nextServerEvent(t, provider, openfeature.ProviderStale)
	polls := len(server.polls())
	waitFor(t, func() bool { return len(server.polls()) >= polls+5 })
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("events while the change is unconfirmed = %v", seen)
	}
	confirmed.Store(true)
	nextServerEvent(t, provider, openfeature.ProviderReady)
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
		t.Fatal("the change was not applied")
	}
}

// The server can be past the announced version already: what it serves is used
// at once and settles the event.
func TestNewerVersionThanAnnouncedIsApplied(t *testing.T) {
	for _, local := range []bool{true, false} {
		t.Run(fmt.Sprintf("local=%v", local), func(t *testing.T) {
			setHintTimings(t, 20*time.Millisecond, time.Hour, time.Hour)
			var newer atomic.Bool
			var hinted atomic.Int32
			publish := make(chan struct{})
			var server *apiServer
			server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Query().Get("flagConfigEtag") == "v2" {
					hinted.Add(1)
				}
				version, value := "v1", false
				if newer.Load() {
					version, value = "v3", true
				}
				switch {
				case r.URL.Path == streamPath:
					w.Header().Set("Content-Type", "text/event-stream")
					w.(http.Flusher).Flush()
					select {
					case <-publish:
						sseHint(w, "v2")
						<-r.Context().Done()
					case <-r.Context().Done():
					}
				case strings.HasSuffix(r.URL.Path, "/evaluate"):
					_ = json.NewEncoder(w).Encode(map[string]any{"flagKey": "f", "value": value, "reason": "STATIC", "variant": "on"})
				default:
					serveDefinitions(w, r, version, value, server.URL+streamPath)
				}
			})
			options := Options{Endpoint: server.URL + "/evaluate", ConfigurationEvents: true}
			if local {
				options.LocalEvaluation, options.RefreshInterval = true, time.Hour
			} else {
				options.CacheTTL = time.Hour
			}
			provider := startServerProvider(t, options)
			waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
			if got := provider.BooleanEvaluation(context.Background(), "f", true, nil); got.Value {
				t.Fatalf("initial evaluation = %#v", got)
			}
			newer.Store(true)
			close(publish)
			seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
			waitFor(t, func() bool { return provider.BooleanEvaluation(context.Background(), "f", false, nil).Value })
			waitFor(t, func() bool { return !provider.hintPending.Load() })
			if hasEvent(seen, openfeature.ProviderStale) || hinted.Load() != 1 {
				t.Fatalf("the event was still chased: %d refetches, %v", hinted.Load(), seen)
			}
		})
	}
}

// ── No READY until a stream connects ───────────────────────────────────────

func TestClientProviderStaysStaleUntilAStreamConnects(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	var blocked atomic.Bool
	blocked.Store(true)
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
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, streamDescriptor(server, 1))
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return server.streamAttempts() >= 5 })
	seen := drainEvents(provider.EventChannel())
	if len(seen) == 0 || seen[0].EventType != openfeature.ProviderStale || hasEvent(seen, openfeature.ProviderReady) {
		t.Fatalf("events while the stream is down = %v", seen)
	}
	for _, event := range seen[1:] {
		if event.EventType == openfeature.ProviderStale {
			t.Fatalf("STALE was repeated: %v", seen)
		}
	}
	blocked.Store(false)
	nextEvent(t, provider, openfeature.ProviderReady)
	if got := provider.ChangeDetection().Mode; got != ChangeDetectionModeStream {
		t.Fatalf("READY with mode %s", got)
	}
}

func TestPollingFallbackEndsTheStaleState(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	server := newDroppableStreams(t)
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: time.Hour, Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return server.streamAttempts() == 1 })
	server.advertise.Store(false)
	server.drop()
	nextEvent(t, provider, openfeature.ProviderStale)
	nextEvent(t, provider, openfeature.ProviderReady)
	if got := provider.ChangeDetection(); got.Mode != ChangeDetectionModePolling || !got.Fallback {
		t.Fatalf("status = %#v", got)
	}
}

func TestFailedInitWithoutAStreamBecomesReadyAndStopsAsking(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	var calls atomic.Int32
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) <= 2 {
			w.WriteHeader(http.StatusBadGateway)
			return
		}
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", DisableRetries: true, Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err == nil {
		t.Fatal("Init must report the failure")
	}
	nextEvent(t, provider, openfeature.ProviderReady)
	if types := eventTypes(provider.EventChannel(), 200*time.Millisecond); countEvents(types, openfeature.ProviderStale)+countEvents(types, openfeature.ProviderReady) != 0 {
		t.Fatalf("events after recovery = %v", types)
	}
	if got := calls.Load(); got != 3 {
		t.Fatalf("%d requests after recovery", got-3)
	}
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone, Reason: "no event stream advertised"}) {
		t.Fatalf("status = %#v", got)
	}
}

// ── Reconnect backoff ──────────────────────────────────────────────────────

func TestReconnectBackoffResetsOnlyAfterAUsefulStream(t *testing.T) {
	tests := map[string]struct {
		stable time.Duration
		serve  func(w http.ResponseWriter)
		fast   bool
	}{
		"closes at once": {stable: time.Hour, serve: func(http.ResponseWriter) {}},
		"stays open":     {stable: 5 * time.Millisecond, serve: func(http.ResponseWriter) { time.Sleep(10 * time.Millisecond) }, fast: true},
		"delivers":       {stable: time.Hour, serve: func(w http.ResponseWriter) { sseHint(w, "v1") }, fast: true},
	}
	for name, test := range tests {
		for _, client := range []bool{true, false} {
			t.Run(fmt.Sprintf("%s, client=%v", name, client), func(t *testing.T) {
				setHintTimings(t, 4*time.Millisecond, time.Millisecond, time.Millisecond)
				setStableDuration(t, test.stable)
				var server *apiServer
				server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
					switch r.URL.Path {
					case streamPath:
						w.Header().Set("Content-Type", "text/event-stream")
						fmt.Fprint(w, ": connected\n\n")
						w.(http.Flusher).Flush()
						test.serve(w)
					case definitionsPath:
						serveDefinitions(w, r, "v1", true, server.URL+streamPath)
					default:
						serveBulk(w, r, `"v1"`, "v1", []map[string]any{boolFlag("f", true)}, streamDescriptor(server, 1))
					}
				})
				if client {
					provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Logger: &recordingLogger{}})
					if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
						t.Fatal(err)
					}
				} else {
					startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", LocalEvaluation: true, ConfigurationEvents: true, RefreshInterval: time.Hour})
				}
				if test.fast {
					waitFor(t, func() bool { return server.streamAttempts() >= 14 })
					return
				}
				// Doubling from 4 ms, eleven attempts take over a second even
				// with the shortest jitter.
				time.Sleep(700 * time.Millisecond)
				if got := server.streamAttempts(); got < 2 || got > 10 {
					t.Fatalf("%d connections in 700 ms", got)
				}
			})
		}
	}
}

// ── Truncated bodies ───────────────────────────────────────────────────────

// truncated promises more bytes than it sends, so the client's read fails.
func truncated(w http.ResponseWriter) {
	w.Header().Set("Content-Length", "1000")
	fmt.Fprint(w, `{"flags":[`)
}

func TestInitCutOffMidBodyRecovers(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	for name, cut := range map[string]func(w http.ResponseWriter, r *http.Request){
		"reset": func(w http.ResponseWriter, _ *http.Request) { truncated(w) },
		"timeout": func(w http.ResponseWriter, r *http.Request) {
			truncated(w)
			w.(http.Flusher).Flush()
			<-r.Context().Done()
		},
	} {
		t.Run(name, func(t *testing.T) {
			var calls atomic.Int32
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if calls.Add(1) == 1 {
					cut(w, r)
					return
				}
				serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, nil)
			})
			provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Timeout: 200 * time.Millisecond, DisableRetries: true, Logger: &recordingLogger{}})
			err := provider.Init(openfeature.EvaluationContext{})
			var flagshipErr *Error
			want := ErrorCodeNetwork
			if name == "timeout" {
				want = ErrorCodeTimeout
			}
			if !errors.As(err, &flagshipErr) || flagshipErr.Code != want || flagshipErr.StatusCode != 0 {
				t.Fatalf("init error = %#v", err)
			}
			nextEvent(t, provider, openfeature.ProviderReady)
		})
	}
}

func TestInvalidBodyIsStillAParseError(t *testing.T) {
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) { fmt.Fprint(w, `{"flags":[`) })
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token"})
	var flagshipErr *Error
	if err := provider.Init(openfeature.EvaluationContext{}); !errors.As(err, &flagshipErr) || flagshipErr.Code != ErrorCodeParse {
		t.Fatalf("init error = %#v", err)
	}
	if got := len(server.bulk()); got != 1 {
		t.Fatalf("%d requests for an invalid body", got)
	}
}

// ── Identify reports READY ─────────────────────────────────────────────────

func TestIdentifyReportsReadyAfterAProblem(t *testing.T) {
	const good = http.StatusOK
	tests := map[string]struct {
		public  bool
		initial int
		// refresh is the status of a background refresh after a good Init.
		refresh int
		problem openfeature.EventType
	}{
		"failed Init, fatal":     {initial: http.StatusUnauthorized},
		"failed Init, transient": {initial: http.StatusBadGateway},
		"stale":                  {initial: good, refresh: http.StatusBadGateway, problem: openfeature.ProviderStale},
		"rejected context":       {initial: good, refresh: http.StatusBadRequest, problem: openfeature.ProviderError},
		"fatal":                  {initial: good, refresh: http.StatusUnauthorized, problem: openfeature.ProviderError},
		"no public flags":        {public: true, initial: http.StatusUnauthorized},
		"healthy":                {initial: good},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			var status atomic.Int32
			status.Store(int32(test.initial))
			server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if code := int(status.Load()); code != good {
					w.WriteHeader(code)
					return
				}
				serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, nil)
			})
			options := ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", DisableRetries: true, Logger: &recordingLogger{}}
			if test.public {
				options.AuthToken = ""
			}
			provider := newTestClientProvider(t, options)
			// Refreshes are driven by hand: no background work can emit READY first.
			setHintTimings(t, time.Hour, time.Hour)
			if err := provider.Init(openfeature.EvaluationContext{}); (err == nil) != (test.initial == good) {
				t.Fatalf("init error = %v", err)
			}
			if test.refresh != 0 {
				status.Store(int32(test.refresh))
				provider.Resume(context.Background())
				nextEvent(t, provider, test.problem)
			}
			drainEvents(provider.EventChannel())
			status.Store(good)
			if err := provider.Identify(context.Background(), openfeature.NewEvaluationContext("user", nil)); err != nil {
				t.Fatal(err)
			}
			seen := drainEvents(provider.EventChannel())
			if want := name != "healthy"; hasEvent(seen, openfeature.ProviderReady) != want {
				t.Fatalf("READY after Identify = %v, want %v; events %v", !want, want, seen)
			}
		})
	}
}

// ── A rejected context stops rediscovery ───────────────────────────────────

func TestRejectedContextStopsStreamRediscovery(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	var rejected atomic.Bool
	drop := make(chan struct{})
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == streamPath && !rejected.Load():
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, ": connected\n\n")
			w.(http.Flusher).Flush()
			select {
			case <-drop:
			case <-r.Context().Done():
			}
		case rejected.Load():
			w.WriteHeader(http.StatusBadRequest)
		default:
			serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, streamDescriptor(server, 1))
		}
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return server.streamAttempts() == 1 })
	rejected.Store(true)
	close(drop)
	nextEvent(t, provider, openfeature.ProviderError)
	time.Sleep(200 * time.Millisecond)
	if got := len(server.bulk()); got != 2 {
		t.Fatalf("%d requests with a rejected context", got-1)
	}
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone, Reason: "evaluation context rejected"}) {
		t.Fatalf("status = %#v", got)
	}
	// Resume checks the context again, and a success reconnects the stream.
	rejected.Store(false)
	drop = make(chan struct{})
	provider.Resume(context.Background())
	nextEvent(t, provider, openfeature.ProviderReady)
	if got := provider.ChangeDetection().Mode; got != ChangeDetectionModeStream {
		t.Fatalf("mode after recovery = %s", got)
	}
}

// ── Pause during rediscovery ───────────────────────────────────────────────

func TestPauseDuringRediscoveryOpensNoStream(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, time.Second)
	rediscovering, release := make(chan struct{}), make(chan struct{})
	drop := make(chan struct{})
	var bulk atomic.Int32
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, ": connected\n\n")
			w.(http.Flusher).Flush()
			if server.streamAttempts() > 1 {
				<-r.Context().Done()
				return
			}
			select {
			case <-drop:
			case <-r.Context().Done():
			}
			return
		}
		if bulk.Add(1) == 2 {
			close(rediscovering)
			<-release
		}
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, streamDescriptor(server, int(bulk.Load())))
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", InactivityDelay: time.Millisecond, Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return server.streamAttempts() == 1 })
	provider.mu.Lock()
	session := provider.session
	provider.mu.Unlock()
	close(drop)
	<-rediscovering
	provider.Pause()
	waitFor(t, session.suspended.Load)
	time.Sleep(20 * time.Millisecond) // suspend also cancels the current listener
	close(release)
	time.Sleep(150 * time.Millisecond)
	if got := server.streamAttempts(); got != 1 {
		t.Fatalf("%d streams opened while paused", got-1)
	}
	provider.Resume(context.Background())
	waitFor(t, func() bool { return server.streamAttempts() == 2 && session.connected.Load() })
	if got := bulk.Load(); got != 3 {
		t.Fatalf("Resume did not refetch: %d requests", got)
	}
}

// ── Settling a change event ────────────────────────────────────────────────

func TestPendingChangeSettledBy(t *testing.T) {
	for _, test := range []struct {
		pending, applied, version, etag string
		want                            bool
	}{
		{"", "v1", "v1", "", true},
		{"v2", "v1", "v2", "", true},
		{"v2", "v1", "v1", `"v1"`, false},
		{"v2", "v1", "v3", `"v3"`, true},
		{"v2", "v1", "", "", true},
		{"v2", "v1", "", `"other"`, true},
		{`"abc"`, "v12", "v12", `"abc"`, true},
		{"abc", "v12", "v12", `W/"abc"`, true},
		{"abc", "v12", "v12", "", false},
	} {
		change := pendingChange{configurationHint: configurationHint{ETag: test.pending}, appliedConfigurationVersion: test.applied}
		if got := change.settledBy(test.version, test.etag); got != test.want {
			t.Errorf("%+v settled = %v", test, got)
		}
	}
}

func TestHintSettlesOnServersWithoutMatchingVersions(t *testing.T) {
	for name, versions := range map[string][2]string{"no version": {"", ""}, "matching ETag": {"v12", "v13"}} {
		for _, client := range []bool{true, false} {
			t.Run(fmt.Sprintf("%s, client=%v", name, client), func(t *testing.T) {
				fastHintRetries(t)
				var hinted atomic.Int32
				var server *apiServer
				server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
					if r.URL.Path == streamPath {
						w.Header().Set("Content-Type", "text/event-stream")
						sseHint(w, `\"abc\"`)
						<-r.Context().Done()
						return
					}
					etag, version := `"old"`, versions[0]
					if r.URL.Query().Get("flagConfigEtag") != "" {
						hinted.Add(1)
						etag, version = `"abc"`, versions[1]
					}
					writeBulk(w, etag, version, []map[string]any{boolFlag("f", true)}, streamDescriptor(server, 1))
				})
				var events <-chan openfeature.Event
				if client {
					provider := newTestClientProvider(t, ClientProviderOptions{OFREPBaseURL: server.URL, AuthToken: "token", Logger: &recordingLogger{}})
					if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
						t.Fatal(err)
					}
					events = provider.EventChannel()
				} else {
					events = startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", CacheTTL: time.Hour, ConfigurationEvents: true}).EventChannel()
				}
				eventsUntil(t, events, openfeature.ProviderConfigChange)
				time.Sleep(100 * time.Millisecond)
				if got := hinted.Load(); got != 1 {
					t.Fatalf("%d refetches for one event", got)
				}
			})
		}
	}
}
