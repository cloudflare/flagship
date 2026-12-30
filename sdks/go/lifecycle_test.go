package flagship

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// ── Cached evaluations ─────────────────────────────────────────────────────

// An evaluation that was in flight while a change cleared the cache must not
// put the value from before the change back.
func TestInFlightEvaluationIsNotCachedAfterAChange(t *testing.T) {
	fastHintRetries(t)
	var changed atomic.Bool
	started, release, publish := make(chan struct{}), make(chan struct{}), make(chan struct{})
	var evaluations atomic.Int32
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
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
		case strings.HasSuffix(r.URL.Path, "/ofrep/v1/evaluate/flags"):
			version := "v1"
			if changed.Load() {
				version = "v2"
			}
			writeBulk(w, `"`+version+`"`, version, nil, []map[string]any{{"type": "sse", "url": server.URL + streamPath}})
		default:
			if evaluations.Add(1) == 1 {
				close(started)
				<-release
				writeEvaluationResponse(w, false, "off", "TARGETING_MATCH")
				return
			}
			writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
		}
	})
	provider := startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", ConfigurationEvents: true, CacheTTL: time.Hour})
	waitFor(t, func() bool { return provider.ChangeDetection().Mode == ChangeDetectionModeStream })

	first := make(chan openfeature.BoolResolutionDetail, 1)
	go func() { first <- provider.BooleanEvaluation(context.Background(), "f", true, nil) }()
	<-started
	changed.Store(true)
	close(publish)
	eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
	close(release)
	if got := <-first; got.Value {
		t.Fatalf("in-flight evaluation = %#v", got)
	}

	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value || got.Reason == openfeature.CachedReason {
		t.Fatalf("evaluation after the change = %#v", got)
	}
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value || got.Reason != openfeature.CachedReason {
		t.Fatalf("the value after the change must be cached: %#v", got)
	}
}

// ── Shutdown and Identify during a foreground refresh ──────────────────────

// slowContext takes far longer to turn into a cache key than a response takes
// to arrive, so another call can land while a refresh applies its result.
func slowContext(user string) openfeature.EvaluationContext {
	values := make([]int, 200_000)
	return openfeature.NewEvaluationContext(user, map[string]any{"values": values})
}

// resumeWhileApplying starts a Resume and returns once its response has been
// received and is being applied. finished is closed when Resume returns.
func resumeWhileApplying(t *testing.T) (provider *ClientProvider, finished chan struct{}) {
	t.Helper()
	var calls atomic.Int32
	answered := make(chan struct{})
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		if strings.Contains(string(body), "user-b") {
			writeBulk(w, `"b"`, "b", []map[string]any{boolFlag("f", false)}, nil)
			return
		}
		call := calls.Add(1)
		writeBulk(w, fmt.Sprintf(`"a%d"`, call), fmt.Sprintf("a%d", call), []map[string]any{boolFlag("f", true)}, nil)
		if call == 2 {
			close(answered)
		}
	})
	provider = newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Logger: &recordingLogger{}})
	if err := provider.Init(slowContext("user-a")); err != nil {
		t.Fatal(err)
	}
	drainEvents(provider.EventChannel())
	finished = make(chan struct{})
	go func() {
		defer close(finished)
		provider.Resume(context.Background())
	}()
	<-answered
	time.Sleep(5 * time.Millisecond)
	return provider, finished
}

func TestShutdownDuringResumeLeavesNothingBehind(t *testing.T) {
	provider, finished := resumeWhileApplying(t)
	provider.Shutdown()
	before := drainEvents(provider.EventChannel())
	<-finished
	if provider.snapshot.Load() != nil {
		t.Fatal("Resume restored the cache after Shutdown")
	}
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("events after Shutdown = %v (before: %v)", seen, before)
	}
	if got := statusOf(provider); got.Mode != ChangeDetectionModeNone || got.Reason != reasonNotInitialized {
		t.Fatalf("status = %#v", got)
	}
}

func TestIdentifyDuringResumeKeepsTheNewContext(t *testing.T) {
	provider, finished := resumeWhileApplying(t)
	if err := provider.Identify(context.Background(), openfeature.NewEvaluationContext("user-b", nil)); err != nil {
		t.Fatal(err)
	}
	drainEvents(provider.EventChannel())
	<-finished
	got := provider.BooleanEvaluation(context.Background(), "f", true, openfeature.FlattenedContext{openfeature.TargetingKey: "user-b"})
	if got.Value || got.Error() != nil {
		t.Fatalf("evaluation for the new context = %#v", got)
	}
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("events for the previous context = %v", seen)
	}
}

// Every side effect of a refresh belongs to the session that started it.
func TestSupersededRefreshHasNoSideEffects(t *testing.T) {
	unauthorized := newError(ErrorCodeBadRequest, "unauthorized", http.StatusUnauthorized, nil)
	badRequest := newError(ErrorCodeBadRequest, "bad context", http.StatusBadRequest, nil)
	for _, public := range []bool{false, true} {
		for name, act := range map[string]func(p *ClientProvider, epoch uint64){
			"unauthorized": func(p *ClientProvider, epoch uint64) { p.handleRefreshError(epoch, unauthorized) },
			"bad context":  func(p *ClientProvider, epoch uint64) { p.handleRefreshError(epoch, badRequest) },
			"failure":      func(p *ClientProvider, epoch uint64) { p.handleRefreshError(epoch, errors.New("down")) },
			"rate limited": func(p *ClientProvider, epoch uint64) {
				p.handleRefreshError(epoch, &rateLimitError{status: http.StatusTooManyRequests, retryAfter: time.Second})
			},
			"success": func(p *ClientProvider, epoch uint64) {
				if applied, _ := p.applyRefresh(epoch, refreshHint, &bulkSnapshot{contextKey: "old"}, true); applied {
					t.Error("a superseded refresh was applied")
				}
			},
		} {
			t.Run(fmt.Sprintf("%s public=%v", name, public), func(t *testing.T) {
				server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
					writeBulk(w, `"e"`, "v", []map[string]any{boolFlag("f", true)}, nil)
				})
				options := ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", Logger: &recordingLogger{}}
				if public {
					options.AuthToken = ""
				}
				provider := newTestClientProvider(t, options)
				if err := provider.Init(openfeature.NewEvaluationContext("user-a", nil)); err != nil {
					t.Fatal(err)
				}
				provider.mu.Lock()
				old := provider.epoch
				provider.mu.Unlock()
				if err := provider.Identify(context.Background(), openfeature.NewEvaluationContext("user-b", nil)); err != nil {
					t.Fatal(err)
				}
				drainEvents(provider.EventChannel())
				snapshot, status := provider.snapshot.Load(), provider.ChangeDetection()
				act(provider, old)
				if provider.snapshot.Load() != snapshot || provider.ChangeDetection() != status || provider.fatal || provider.stale || provider.badContext || provider.noPublicFlags {
					t.Fatal("a superseded refresh changed the provider")
				}
				if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
					t.Fatalf("events = %v", seen)
				}
			})
		}
	}
}

// blockingLogger blocks on the message logged once definitions are applied.
type blockingLogger struct {
	recordingLogger
	armed           atomic.Bool
	logged, release chan struct{}
}

func (l *blockingLogger) DebugContext(_ context.Context, message string, _ ...any) {
	if strings.Contains(message, "snapshot updated") && l.armed.CompareAndSwap(true, false) {
		close(l.logged)
		<-l.release
	}
}

func TestDefinitionsRefreshEmitsNothingAfterShutdown(t *testing.T) {
	var calls atomic.Int32
	server := newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		call := calls.Add(1)
		serveDefinitions(w, r, fmt.Sprintf("v%d", call), call > 1, "")
	})
	logger := &blockingLogger{logged: make(chan struct{}), release: make(chan struct{})}
	provider := startServerProvider(t, Options{Endpoint: server.URL + "/evaluate", LocalEvaluation: true, RefreshInterval: time.Hour, Logging: true, Logger: logger})
	logger.armed.Store(true)
	finished := make(chan struct{})
	go func() {
		defer close(finished)
		_ = provider.fetchAndApplySnapshot(context.Background(), false, provider.epoch.Load())
	}()
	<-logger.logged
	provider.Shutdown()
	drainEvents(provider.EventChannel())
	close(logger.release)
	<-finished
	if seen := drainEvents(provider.EventChannel()); len(seen) != 0 {
		t.Fatalf("events after Shutdown = %v", seen)
	}
	if provider.snapshot.Load() != nil {
		t.Fatal("the definitions were restored after Shutdown")
	}
}

// ── Settling a change event with a later version ───────────────────────────

// hintedServer serves v1 until a request carries the hint v2, which hinted
// answers. It returns the number of hinted requests.
func hintedServer(t *testing.T, hinted func(w http.ResponseWriter, call int32)) (*apiServer, *atomic.Int32) {
	t.Helper()
	var calls atomic.Int32
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.URL.Path == streamPath:
			w.Header().Set("Content-Type", "text/event-stream")
			sseHint(w, "v2")
			<-r.Context().Done()
		case r.URL.Query().Get("flagConfigEtag") == "v2":
			hinted(w, calls.Add(1))
		default:
			serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", false)}, streamDescriptor(server, 1))
		}
	})
	return server, &calls
}

func TestClientProviderSettlesAnEventWithALaterVersion(t *testing.T) {
	fastHintRetries(t)
	server, hinted := hintedServer(t, func(w http.ResponseWriter, call int32) {
		if call <= 3 {
			// Not confirmed yet: the event stays pending.
			w.WriteHeader(http.StatusServiceUnavailable)
			return
		}
		writeBulk(w, `"e3"`, "v3", []map[string]any{boolFlag("f", true)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", DisableRetries: true, Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
	if !hasEvent(seen, openfeature.ProviderStale) || !hasEvent(seen, openfeature.ProviderReady) {
		t.Fatalf("events = %v", seen)
	}
	time.Sleep(100 * time.Millisecond)
	if got := hinted.Load(); got != 4 {
		t.Fatalf("%d refetches; v3 must settle the event for v2", got)
	}
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
		t.Fatal("v3 was not applied")
	}
}

func TestClientProviderRetriesAnUnchangedVersionALimitedNumberOfTimes(t *testing.T) {
	fastHintRetries(t)
	server, hinted := hintedServer(t, func(w http.ResponseWriter, _ int32) {
		writeBulk(w, `"e1"`, "v1", []map[string]any{boolFlag("f", false)}, nil)
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", DisableRetries: true, Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	want := int32(len(hintRetryDelays) + 1)
	waitFor(t, func() bool { return hinted.Load() >= want })
	time.Sleep(100 * time.Millisecond)
	if got := hinted.Load(); got != want {
		t.Fatalf("%d refetches, want %d", got, want)
	}
}

// A stream that drops during those retries must not lose the event when the
// reconnect refetch still finds the version from before it.
func TestClientProviderKeepsAnUnsettledEventAcrossAReconnect(t *testing.T) {
	setHintTimings(t, 5*time.Millisecond, 20*time.Millisecond, 20*time.Millisecond, 20*time.Millisecond)
	var hinted, streams atomic.Int32
	drop := make(chan struct{})
	var server *apiServer
	server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == streamPath {
			w.Header().Set("Content-Type", "text/event-stream")
			w.(http.Flusher).Flush()
			if streams.Add(1) == 1 {
				sseHint(w, "v2")
				<-drop
				return
			}
			<-r.Context().Done()
			return
		}
		version, value := "v1", false
		if r.URL.Query().Get("flagConfigEtag") == "v2" {
			call := hinted.Add(1)
			if call == 1 {
				close(drop)
			}
			if call >= 3 {
				version, value = "v2", true
			}
		}
		writeBulk(w, `"`+version+`"`, version, []map[string]any{boolFlag("f", value)}, streamDescriptor(server, 1))
	})
	provider := newTestClientProvider(t, ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: server.URL, AuthToken: "token", DisableRetries: true, Logger: &recordingLogger{}})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return provider.BooleanEvaluation(context.Background(), "f", false, nil).Value })
}
