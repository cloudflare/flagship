package flagship

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// droppableStreams serves bulk evaluations and one event stream that the test
// can drop and stop advertising.
type droppableStreams struct {
	*apiServer
	advertise atomic.Bool
	tickets   atomic.Int32
	mu        sync.Mutex
	dropped   chan struct{}
}

func newDroppableStreams(t *testing.T) *droppableStreams {
	t.Helper()
	s := &droppableStreams{dropped: make(chan struct{})}
	s.advertise.Store(true)
	s.apiServer = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			s.mu.Lock()
			dropped := s.dropped
			s.mu.Unlock()
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, ": connected\n\n")
			w.(http.Flusher).Flush()
			select {
			case <-r.Context().Done():
			case <-dropped:
			}
			return
		}
		var streams []map[string]any
		if s.advertise.Load() && r.Header.Get("Flagship-Event-Stream") == "sse" {
			streams = streamDescriptor(s.apiServer, int(s.tickets.Add(1)))
		}
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", true)}, streams)
	})
	return s
}

// drop ends every open stream connection.
func (s *droppableStreams) drop() {
	s.mu.Lock()
	defer s.mu.Unlock()
	close(s.dropped)
	s.dropped = make(chan struct{})
}

// ── A failed Init or Identify ──────────────────────────────────────────────

func TestTransientFailureAtInitKeepsChangeDetectionRunning(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, time.Second)
	public := ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no credentials"}
	tests := map[string]struct {
		options ClientProviderOptions
		// status and retryAfter describe the failing response.
		status     int
		retryAfter string
		// advertise makes successful responses carry a stream.
		advertise bool
		failed    ChangeDetectionStatus
		recovered ChangeDetectionStatus
	}{
		"public, 503 with Retry-After": {
			options: ClientProviderOptions{AppID: "app", AccountID: "acct", FallbackPollInterval: 20 * time.Millisecond},
			status:  http.StatusServiceUnavailable, retryAfter: "1", failed: public, recovered: public,
		},
		"public, 429 without Retry-After": {
			options: ClientProviderOptions{AppID: "app", AccountID: "acct", FallbackPollInterval: 20 * time.Millisecond},
			status:  http.StatusTooManyRequests, failed: public, recovered: public,
		},
		"public, 502": {
			options: ClientProviderOptions{AppID: "app", AccountID: "acct", FallbackPollInterval: 20 * time.Millisecond},
			status:  http.StatusBadGateway, failed: public, recovered: public,
		},
		"credentials, no stream advertised": {
			options:   ClientProviderOptions{AppID: "app", AccountID: "acct", AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond},
			status:    http.StatusBadGateway,
			failed:    ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "evaluation failed"},
			recovered: ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no event stream advertised"},
		},
		"credentials, stream advertised": {
			options: ClientProviderOptions{AppID: "app", AccountID: "acct", AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond},
			status:  http.StatusBadGateway, advertise: true,
			failed:    ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "evaluation failed"},
			recovered: ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeStream},
		},
		"credentials, no polling fallback": {
			options: ClientProviderOptions{AppID: "app", AccountID: "acct", AuthToken: "token", StreamFallback: StreamFallbackNone},
			status:  http.StatusBadGateway, advertise: true,
			failed:    ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone, Reason: "evaluation failed"},
			recovered: ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeStream},
		},
		"credentials, polling": {
			options:   ClientProviderOptions{AppID: "app", AccountID: "acct", AuthToken: "token", ChangeDetection: ChangeDetectionPolling, PollInterval: 20 * time.Millisecond},
			status:    http.StatusInternalServerError,
			failed:    ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling},
			recovered: ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling},
		},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			var failing atomic.Bool
			failing.Store(true)
			var server *apiServer
			server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				switch {
				case r.URL.Path == streamPath:
					holdStream(w, r)
				case failing.Load():
					if test.retryAfter != "" {
						w.Header().Set("Retry-After", test.retryAfter)
					}
					w.WriteHeader(test.status)
				default:
					var streams []map[string]any
					if test.advertise && r.Header.Get("Flagship-Event-Stream") == "sse" {
						streams = streamDescriptor(server, 1)
					}
					serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("flag", true)}, streams)
				}
			})
			options := test.options
			options.BaseURL, options.DisableRetries, options.Logger = server.URL, true, &recordingLogger{}
			provider := newTestClientProvider(t, options)

			err := provider.Init(openfeature.EvaluationContext{})
			var initErr *openfeature.ProviderInitError
			if err == nil || errors.As(err, &initErr) {
				t.Fatalf("init error = %v; want a non-fatal error", err)
			}
			if got := statusOf(provider); got != test.failed {
				t.Fatalf("status after the failed Init = %#v", got)
			}
			if detail := provider.BooleanEvaluation(context.Background(), "flag", false, nil).ResolutionDetail(); detail.ErrorCode != openfeature.ProviderNotReadyCode {
				t.Fatalf("evaluation before recovery = %#v", detail)
			}
			if test.retryAfter != "" {
				time.Sleep(400 * time.Millisecond)
				if got := len(server.bulk()); got != 1 {
					t.Fatalf("%d requests inside Retry-After", got-1)
				}
			} else {
				// The provider keeps asking while the server keeps failing.
				waitFor(t, func() bool { return len(server.bulk()) >= 3 })
			}

			failing.Store(false)
			nextEvent(t, provider, openfeature.ProviderReady)
			if got := provider.BooleanEvaluation(context.Background(), "flag", false, nil); !got.Value {
				t.Fatalf("evaluation after recovery = %#v", got.ResolutionDetail())
			}
			waitFor(t, func() bool { return statusOf(provider) == test.recovered })
			if test.retryAfter != "" {
				requests := server.bulk()
				if wait := requests[1].at.Sub(requests[0].at); wait < 950*time.Millisecond {
					t.Fatalf("asked again %s after a Retry-After of 1 s", wait)
				}
			}
		})
	}
}

func TestRejectedCredentialsAtInitStayFatal(t *testing.T) {
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(http.StatusUnauthorized) })
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 10 * time.Millisecond})
	var initErr *openfeature.ProviderInitError
	if err := provider.Init(openfeature.EvaluationContext{}); !errors.As(err, &initErr) || initErr.ErrorCode != openfeature.ProviderFatalCode {
		t.Fatalf("init error = %v", err)
	}
	time.Sleep(150 * time.Millisecond)
	if got := len(server.bulk()); got != 1 {
		t.Fatalf("%d requests after a fatal Init", got-1)
	}
}

func TestIdentifyInsideRetryAfterRecovers(t *testing.T) {
	var calls atomic.Int32
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 2 {
			w.Header().Set("Retry-After", "1")
			w.WriteHeader(http.StatusTooManyRequests)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 20 * time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, provider, openfeature.ProviderStale)

	// The server asked for a pause: Identify fails without sending a request,
	// and the provider loads the new context once the pause is over.
	user := openfeature.NewEvaluationContext("user-2", nil)
	if err := provider.Identify(context.Background(), user); err == nil {
		t.Fatal("Identify inside Retry-After must fail")
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("Identify sent %d requests inside Retry-After", got-2)
	}
	flat := openfeature.FlattenedContext{openfeature.TargetingKey: "user-2"}
	if detail := provider.BooleanEvaluation(context.Background(), "public-flag", false, flat).ResolutionDetail(); detail.ErrorCode != openfeature.ProviderNotReadyCode {
		t.Fatalf("evaluation before recovery = %#v", detail)
	}
	nextEvent(t, provider, openfeature.ProviderReady)
	if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, flat); !got.Value {
		t.Fatalf("evaluation after recovery = %#v", got.ResolutionDetail())
	}
	requests := server.bulk()
	if wait := requests[2].at.Sub(requests[1].at); wait < 950*time.Millisecond {
		t.Fatalf("asked again %s after a Retry-After of 1 s", wait)
	}
}

// ── Poll scheduling ────────────────────────────────────────────────────────

func TestPollBacksOffAfter429WithoutRetryAfter(t *testing.T) {
	setPollTimings(t, func() { pollJitter = noJitter })
	var calls atomic.Int32
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if n := calls.Add(1); n == 2 || n == 3 {
			w.WriteHeader(http.StatusTooManyRequests)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 50 * time.Millisecond, Retries: 3, RetryDelay: time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, provider, openfeature.ProviderStale)
	nextEvent(t, provider, openfeature.ProviderReady)
	// Init, a poll after 50 ms, then backoff: 100 ms and 200 ms. A 429 is
	// never retried within a poll.
	waits := gaps(server.bulk()[:4])
	for i, minimum := range []time.Duration{50, 100, 200} {
		if waits[i] < minimum*time.Millisecond*9/10 {
			t.Fatalf("wait %d = %s, want at least %d ms (all: %v)", i, waits[i], minimum, waits)
		}
	}
}

func TestSuccessfulRefreshRestartsThePollSchedule(t *testing.T) {
	// While the app answers 401 the next poll is ten seconds away.
	setPollTimings(t, func() { pollJitter, noPublicFlagsMinInterval = noJitter, 10*time.Second })
	var public atomic.Bool
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if !public.Load() {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 20 * time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err == nil {
		t.Fatal("Init must report that the app has no public flags")
	}
	time.Sleep(50 * time.Millisecond) // let the poller arm its ten-second wait

	public.Store(true)
	provider.Resume(context.Background())
	nextEvent(t, provider, openfeature.ProviderReady)
	// Polling is back on the 20 ms interval at once, not after the old wait.
	count := len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= count+3 })
}

func TestPauseAndResumeWhilePolling(t *testing.T) {
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	// Pause closes event streams; it does not stop polling.
	polling := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 20 * time.Millisecond})
	if err := polling.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	polling.Pause()
	count := len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= count+3 })
	polling.Shutdown()

	// Resume revalidates at once instead of waiting for the next poll.
	slow := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: time.Minute})
	if err := slow.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	count = len(server.bulk())
	slow.Pause()
	slow.Resume(context.Background())
	requests := server.bulk()
	if len(requests) != count+1 || requests[count].header.Get("If-None-Match") != `"p1"` {
		t.Fatalf("Resume sent %d requests", len(requests)-count)
	}
}

func TestNoRequestsAfterShutdown(t *testing.T) {
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, FallbackPollInterval: 10 * time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return len(server.bulk()) >= 3 })
	provider.Shutdown()
	count := len(server.bulk())
	time.Sleep(150 * time.Millisecond)
	if got := len(server.bulk()); got != count {
		t.Fatalf("%d requests after Shutdown", got-count)
	}
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModeNone, Reason: "not initialized"}) {
		t.Fatalf("status after Shutdown = %#v", got)
	}
}

// ── Streams that stop being advertised ─────────────────────────────────────

func TestPollStartsANewSessionOnceAStreamIsAdvertisedAgain(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, time.Second)
	logger := &recordingLogger{}
	server := newDroppableStreams(t)
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond, Logger: logger,
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return server.streamAttempts() == 1 })
	if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeStream}) {
		t.Fatalf("status = %#v", got)
	}

	// The server stops advertising a stream: the session ends and polls take over.
	server.advertise.Store(false)
	server.drop()
	want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no event stream advertised"}
	waitFor(t, func() bool { return statusOf(provider) == want })
	polls := len(server.polls())
	waitFor(t, func() bool { return len(server.polls()) >= polls+2 })
	if got := server.streamAttempts(); got != 1 {
		t.Fatalf("%d stream attempts with no stream advertised", got-1)
	}

	// A poll that finds a stream again starts a new session, and polling stops.
	server.advertise.Store(true)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
	settled := len(server.polls())
	time.Sleep(150 * time.Millisecond)
	if got := len(server.polls()); got != settled {
		t.Fatalf("%d polls after the stream opened", got-settled)
	}
	if logger.count("WARN", "Real-time updates are unavailable (no event stream advertised)") != 1 || logger.count("INFO", "Real-time updates resumed.") != 1 {
		t.Fatalf("logs = %v", logger.entries)
	}
}

func TestStreamFallbackNoneReportsAStreamThatIsNoLongerAdvertised(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, time.Second)
	server := newDroppableStreams(t)
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", StreamFallback: StreamFallbackNone, Logger: &recordingLogger{},
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return server.streamAttempts() == 1 })

	server.advertise.Store(false)
	server.drop()
	want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModeNone, Reason: "no event stream advertised"}
	waitFor(t, func() bool { return statusOf(provider) == want })
	// The reason stays accurate while the provider keeps rediscovering.
	count := len(server.bulk())
	waitFor(t, func() bool { return len(server.bulk()) >= count+3 })
	if got := statusOf(provider); got != want {
		t.Fatalf("status = %#v", got)
	}

	server.advertise.Store(true)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
}

// ── Fallback on a server that advertises a stream with every poll ──────────

func TestFallbackPollsThatAlwaysReturnAFullResponse(t *testing.T) {
	// A slow reconnect, so only fallback polls can find the stream again.
	setHintTimings(t, 10*time.Second, time.Second)
	var full, changed atomic.Bool
	full.Store(true)
	var tickets atomic.Int32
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
		// A request that asks for a stream gets a full response with a fresh
		// stream URL, whatever its If-None-Match says.
		if r.Header.Get("Flagship-Event-Stream") == "sse" {
			writeBulk(w, etag, "v1", []map[string]any{boolFlag("private-flag", value)}, streamDescriptor(server, int(tickets.Add(1))))
			return
		}
		serveBulk(w, r, etag, "v1", []map[string]any{boolFlag("private-flag", value)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 30 * time.Millisecond, Logger: &recordingLogger{},
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "stream capacity reached"}
	waitFor(t, func() bool { return statusOf(provider) == want })

	// Unchanged polls return a full body, never a 304, and report nothing.
	waitFor(t, func() bool { return len(server.polls()) >= 4 })
	for _, request := range server.polls() {
		if request.header.Get("Flagship-Event-Stream") != "sse" {
			t.Fatalf("a fallback poll did not ask for a stream: %v", request.header)
		}
	}
	if seen := drainEvents(provider.EventChannel()); hasEvent(seen, openfeature.ProviderConfigChange) || hasEvent(seen, openfeature.ProviderStale) {
		t.Fatalf("events for unchanged polls = %v", seen)
	}
	if got := statusOf(provider); got != want {
		t.Fatalf("status = %#v", got)
	}

	changed.Store(true)
	event := nextEvent(t, provider, openfeature.ProviderConfigChange)
	if len(event.FlagChanges) != 1 || event.FlagChanges[0] != "private-flag" {
		t.Fatalf("flag changes = %v", event.FlagChanges)
	}

	// Capacity returns: the stream URL from the next poll connects, and polling stops.
	full.Store(false)
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })
	settled := len(server.polls())
	time.Sleep(150 * time.Millisecond)
	if got := len(server.polls()); got != settled {
		t.Fatalf("%d polls after the stream opened", got-settled)
	}
}

// ── Logging and credentials ────────────────────────────────────────────────

func TestFallbackIsLoggedOncePerOutageAcrossIdentify(t *testing.T) {
	logger := &recordingLogger{}
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("private-flag", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{
		AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", FallbackPollInterval: 20 * time.Millisecond, Logger: logger,
	})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	for _, user := range []string{"user-1", "user-2", "user-3"} {
		if err := provider.Identify(context.Background(), openfeature.NewEvaluationContext(user, nil)); err != nil {
			t.Fatal(err)
		}
		want := ChangeDetectionStatus{Access: AccessAuthenticated, Mode: ChangeDetectionModePolling, Fallback: true, Reason: "no event stream advertised"}
		if got := statusOf(provider); got != want {
			t.Fatalf("status after Identify = %#v", got)
		}
		// Polling restarts for each context.
		count := len(server.polls())
		waitFor(t, func() bool { return len(server.polls()) >= count+2 })
	}
	if got := logger.count("WARN", "Real-time updates are unavailable"); got != 1 {
		t.Fatalf("the outage was logged %d times: %v", got, logger.entries)
	}
}

func TestEmptyAuthorizationHeaderIsNotACredential(t *testing.T) {
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == publicEvalPath {
			writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
			return
		}
		serveBulk(w, r, `"p1"`, "pv1", []map[string]any{boolFlag("public-flag", true)}, nil)
	})
	// For example "Authorization": os.Getenv("TOKEN") with the variable unset.
	headers := http.Header{"Authorization": []string{""}, "X-Trace": []string{"1"}}
	client, err := NewClientProvider(ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, Headers: headers, StreamFallback: StreamFallbackNone, Logger: &recordingLogger{}})
	if err != nil {
		t.Fatal(err)
	}
	defer client.Shutdown()
	if err := client.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	if got := client.ChangeDetection().Access; got != AccessPublic {
		t.Fatalf("access = %s", got)
	}
	provider, err := NewProvider(Options{AppID: "app", AccountID: "acct", BaseURL: server.URL, Headers: headers, Logger: &recordingLogger{}})
	if err != nil {
		t.Fatal(err)
	}
	if got := provider.BooleanEvaluation(context.Background(), "public-flag", false, nil); !got.Value {
		t.Fatalf("evaluation = %#v", got.ResolutionDetail())
	}
	requests := server.bulk()
	if len(requests) != 2 || requests[0].path != publicBulkPath || requests[1].path != publicEvalPath {
		t.Fatalf("requests = %v", requests)
	}
	for _, request := range requests {
		if _, sent := request.header["Authorization"]; sent || request.header.Get("X-Trace") != "1" {
			t.Fatalf("headers = %v", request.header)
		}
	}
}
