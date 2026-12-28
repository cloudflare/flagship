package flagship

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// setHintTimings shortens the hint retry and stream reconnect backoff for a test.
func setHintTimings(t *testing.T, reconnect time.Duration, retries ...time.Duration) {
	t.Helper()
	previousRetries, previousReconnect := hintRetryDelays, streamReconnectBaseDelay
	hintRetryDelays, streamReconnectBaseDelay = retries, reconnect
	t.Cleanup(func() { hintRetryDelays, streamReconnectBaseDelay = previousRetries, previousReconnect })
}

func fastHintRetries(t *testing.T) {
	t.Helper()
	delay := 5 * time.Millisecond
	setHintTimings(t, 20*time.Millisecond, delay, delay, delay, delay, delay)
}

// eventsUntil collects provider events up to and including the first of type want.
func eventsUntil(t *testing.T, events <-chan openfeature.Event, want openfeature.EventType) []openfeature.Event {
	t.Helper()
	var seen []openfeature.Event
	timeout := time.After(3 * time.Second)
	for {
		select {
		case event := <-events:
			seen = append(seen, event)
			if event.EventType == want {
				return seen
			}
		case <-timeout:
			t.Fatalf("no %s event; saw %v", want, seen)
		}
	}
}

func hasEvent(events []openfeature.Event, eventType openfeature.EventType) bool {
	for _, event := range events {
		if event.EventType == eventType {
			return true
		}
	}
	return false
}

func drainEvents(events <-chan openfeature.Event) []openfeature.Event {
	var seen []openfeature.Event
	for {
		select {
		case event := <-events:
			seen = append(seen, event)
		default:
			return seen
		}
	}
}

func sseHint(w http.ResponseWriter, etag string) {
	fmt.Fprintf(w, "data: {\"type\":\"refetchEvaluation\",\"etag\":\"%s\"}\n\n", etag)
	w.(http.Flusher).Flush()
}

// A hinted refetch that still returns 503 after the HTTP retries and the first
// round of backoff must stay pending: the provider stays STALE, keeps the old
// values, and applies the change as soon as the server can confirm the version.
func TestClientProviderKeepsPendingHintWhileRefetchReturns503(t *testing.T) {
	fastHintRetries(t)
	var hinted atomic.Int32
	release := make(chan struct{})
	var server *bulkServer
	server = newBulkServer(t, func(w http.ResponseWriter, r *http.Request, call int) {
		if call == -1 {
			w.Header().Set("Content-Type", "text/event-stream")
			sseHint(w, "v2")
			<-r.Context().Done()
			return
		}
		if r.URL.Query().Get("flagConfigEtag") == "v2" {
			hinted.Add(1)
			select {
			case <-release:
				writeBulk(w, `"e2"`, "v2", []map[string]any{boolFlag("f", true)}, nil)
			default:
				w.WriteHeader(http.StatusServiceUnavailable)
			}
			return
		}
		writeBulk(w, `"e1"`, "v1", []map[string]any{boolFlag("f", false)}, []map[string]any{{"type": "sse", "url": server.URL + "/s?ticket=1"}})
	})
	provider := newTestClientProvider(t, ClientProviderOptions{Endpoint: server.endpoint(), AuthToken: "token", Retries: 1, RetryDelay: time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, provider, openfeature.ProviderStale)
	// Six refetches of two HTTP attempts each used to be the end of it.
	waitFor(t, func() bool { return hinted.Load() >= 20 })
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); got.Value {
		t.Fatal("the old value must be served while the refetch is pending")
	}
	if seen := drainEvents(provider.EventChannel()); hasEvent(seen, openfeature.ProviderReady) || hasEvent(seen, openfeature.ProviderConfigChange) {
		t.Fatalf("stale data was reported as fresh: %v", seen)
	}
	provider.mu.Lock()
	stale := provider.stale
	provider.mu.Unlock()
	if !stale {
		t.Fatal("the provider must stay stale while the refetch is pending")
	}
	if got := len(server.calls()) - int(hinted.Load()); got != 1 {
		t.Fatalf("unhinted requests while pending = %d", got)
	}

	close(release)
	seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
	if !hasEvent(seen, openfeature.ProviderReady) {
		t.Fatalf("no READY before the change: %v", seen)
	}
	if changed := seen[len(seen)-1].FlagChanges; len(changed) != 1 || changed[0] != "f" {
		t.Fatalf("flag changes = %v", changed)
	}
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
		t.Fatal("the change was not applied")
	}
	settled := hinted.Load()
	time.Sleep(100 * time.Millisecond)
	if hinted.Load() != settled {
		t.Fatal("the hint was refetched again after it was applied")
	}
}

func TestClientProviderNewerHintSupersedesPendingHint(t *testing.T) {
	// The second backoff never elapses, so only a newer event can end the wait.
	setHintTimings(t, 20*time.Millisecond, 5*time.Millisecond, time.Hour)
	var stale, newer atomic.Int32
	publish := make(chan struct{})
	var server *bulkServer
	server = newBulkServer(t, func(w http.ResponseWriter, r *http.Request, call int) {
		if call == -1 {
			w.Header().Set("Content-Type", "text/event-stream")
			sseHint(w, "v2")
			select {
			case <-publish:
				sseHint(w, "v3")
			case <-r.Context().Done():
			}
			<-r.Context().Done()
			return
		}
		switch r.URL.Query().Get("flagConfigEtag") {
		case "v2":
			stale.Add(1)
			w.WriteHeader(http.StatusServiceUnavailable)
		case "v3":
			newer.Add(1)
			writeBulk(w, `"e3"`, "v3", []map[string]any{boolFlag("f", true)}, nil)
		default:
			writeBulk(w, `"e1"`, "v1", []map[string]any{boolFlag("f", false)}, []map[string]any{{"type": "sse", "url": server.URL + "/s?ticket=1"}})
		}
	})
	provider := newTestClientProvider(t, ClientProviderOptions{Endpoint: server.endpoint(), AuthToken: "token", Retries: 1, RetryDelay: time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	waitFor(t, func() bool { return stale.Load() == 4 })
	close(publish)
	nextEvent(t, provider, openfeature.ProviderConfigChange)
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
		t.Fatal("the newer version was not applied")
	}
	time.Sleep(100 * time.Millisecond)
	if stale.Load() != 4 || newer.Load() != 1 {
		t.Fatalf("requests after superseding: v2 = %d, v3 = %d", stale.Load(), newer.Load())
	}
}

// A stream that drops while a hint is pending must not let the reconnect
// refetch pass off the old version as fresh: the rediscovery carries the hint.
func TestClientProviderReconnectCarriesPendingHint(t *testing.T) {
	setHintTimings(t, 20*time.Millisecond, time.Hour)
	var hinted, rediscoveries atomic.Int32
	var unhinted atomic.Bool
	drop := make(chan struct{})
	var server *bulkServer
	server = newBulkServer(t, func(w http.ResponseWriter, r *http.Request, call int) {
		if call == -1 {
			w.Header().Set("Content-Type", "text/event-stream")
			if r.URL.Query().Get("ticket") == "1" {
				sseHint(w, "v2")
				select {
				case <-drop:
				case <-r.Context().Done():
				}
				return
			}
			fmt.Fprint(w, ": connected\n\n")
			w.(http.Flusher).Flush()
			<-r.Context().Done()
			return
		}
		streams := func(ticket int) []map[string]any {
			return []map[string]any{{"type": "sse", "url": fmt.Sprintf("%s/s?ticket=%d", server.URL, ticket)}}
		}
		discover := r.Header.Get("Flagship-Event-Stream") == "sse"
		switch {
		case call == 1:
			writeBulk(w, `"e1"`, "v1", []map[string]any{boolFlag("f", false)}, streams(1))
		case r.URL.Query().Get("flagConfigEtag") != "v2":
			// An unhinted refetch still sees the previous version.
			unhinted.Store(true)
			writeBulk(w, `"e1"`, "v1", []map[string]any{boolFlag("f", false)}, streams(2))
		case !discover:
			hinted.Add(1)
			w.WriteHeader(http.StatusServiceUnavailable)
		case rediscoveries.Add(1) <= 4:
			w.WriteHeader(http.StatusServiceUnavailable)
		default:
			writeBulk(w, `"e2"`, "v2", []map[string]any{boolFlag("f", true)}, streams(2))
		}
	})
	provider := newTestClientProvider(t, ClientProviderOptions{Endpoint: server.endpoint(), AuthToken: "token", Retries: 1, RetryDelay: time.Millisecond})
	if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	nextEvent(t, provider, openfeature.ProviderStale)
	waitFor(t, func() bool { return hinted.Load() == 2 })
	close(drop)
	seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
	if unhinted.Load() {
		t.Fatal("the reconnect refetch dropped the pending hint")
	}
	if got := provider.BooleanEvaluation(context.Background(), "f", false, nil); !got.Value {
		t.Fatalf("the change was not applied; events %v", seen)
	}
	waitFor(t, func() bool {
		provider.mu.Lock()
		defer provider.mu.Unlock()
		return provider.session != nil && provider.session.connected.Load()
	})
	if rediscoveries.Load() != 5 {
		t.Fatalf("rediscoveries = %d", rediscoveries.Load())
	}
}

// hintServer serves definitions or bulk evaluation plus one event stream for
// the server provider tests. The hinted version is confirmed only after release.
type hintServer struct {
	*httptest.Server
	local        bool
	mu           sync.Mutex
	hinted       map[string]int
	unhintedSeen int
	streams      int
	release      chan struct{}
	onStream     func(w http.ResponseWriter, r *http.Request, ticket int)
}

func newHintServer(t *testing.T, local bool, onStream func(w http.ResponseWriter, r *http.Request, ticket int)) *hintServer {
	t.Helper()
	server := &hintServer{local: local, hinted: map[string]int{}, release: make(chan struct{}), onStream: onStream}
	write := func(w http.ResponseWriter, r *http.Request, version string) {
		payload := map[string]any{"metadata": map[string]any{"version": version}}
		if local {
			w.Header().Set("ETag", version)
			payload["flags"] = map[string]any{"enabled": map[string]any{
				"key": "enabled", "enabled": true, "default_variation": "on",
				"variations": map[string]any{"on": version != "v1"}, "rules": []any{},
			}}
		}
		if r.Header.Get("Flagship-Event-Stream") == "sse" {
			server.mu.Lock()
			server.streams++
			ticket := server.streams
			server.mu.Unlock()
			payload["eventStreams"] = []map[string]string{{"type": "sse", "url": fmt.Sprintf("%s/events?ticket=%d", server.URL, ticket)}}
		}
		_ = json.NewEncoder(w).Encode(payload)
	}
	server.Server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/definitions", "/ofrep/v1/evaluate/flags":
			hint := r.URL.Query().Get("flagConfigEtag")
			released := false
			select {
			case <-server.release:
				released = true
			default:
			}
			server.mu.Lock()
			if hint != "" {
				server.hinted[hint]++
			} else if r.Header.Get("Flagship-Event-Stream") == "" && len(server.hinted) > 0 {
				server.unhintedSeen++
			}
			server.mu.Unlock()
			switch {
			case hint == "v3":
				write(w, r, "v3")
			case hint == "v2" && !released:
				w.WriteHeader(http.StatusServiceUnavailable)
			case hint == "v2" || released:
				write(w, r, "v2")
			default:
				// An unhinted request still sees the previous version.
				write(w, r, "v1")
			}
		case "/events":
			var ticket int
			fmt.Sscan(r.URL.Query().Get("ticket"), &ticket)
			w.Header().Set("Content-Type", "text/event-stream")
			fmt.Fprint(w, ": connected\n\n")
			w.(http.Flusher).Flush()
			server.onStream(w, r, ticket)
		case "/evaluate":
			released := false
			select {
			case <-server.release:
				released = true
			default:
			}
			writeEvaluationResponse(w, released, "on", "DEFAULT")
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	t.Cleanup(server.Close)
	return server
}

func (s *hintServer) hintedCount(version string) int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.hinted[version]
}

// unhinted counts refetches without a hint made after the first hinted one.
func (s *hintServer) unhinted() int {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.unhintedSeen
}

func (s *hintServer) provider(t *testing.T) *ServerProvider {
	t.Helper()
	options := Options{Endpoint: s.URL + "/evaluate", AuthToken: "private", ConfigurationEvents: true, Retries: 1, RetryDelay: time.Millisecond}
	if s.local {
		options.AccountID, options.LocalEvaluation, options.RefreshInterval = "acct", true, time.Hour
	} else {
		options.CacheTTL = time.Hour
	}
	provider, err := NewProvider(options)
	if err != nil {
		t.Fatal(err)
	}
	if err := provider.InitWithContext(context.Background(), openfeature.NewTargetlessEvaluationContext(nil)); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(provider.Shutdown)
	return provider
}

func serverProviderModes(t *testing.T, run func(t *testing.T, local bool)) {
	t.Run("local evaluation", func(t *testing.T) { run(t, true) })
	t.Run("HTTP evaluation", func(t *testing.T) { run(t, false) })
}

func TestServerProviderKeepsPendingHintWhileRefetchReturns503(t *testing.T) {
	serverProviderModes(t, func(t *testing.T, local bool) {
		fastHintRetries(t)
		server := newHintServer(t, local, func(w http.ResponseWriter, r *http.Request, ticket int) {
			if ticket == 1 {
				sseHint(w, "v2")
			}
			<-r.Context().Done()
		})
		provider := server.provider(t)
		seen := eventsUntil(t, provider.EventChannel(), openfeature.ProviderStale)
		// Five refetches of two HTTP attempts each used to end in a reconnect
		// whose unhinted refetch accepted the previous version as fresh.
		waitFor(t, func() bool { return server.hintedCount("v2") >= 20 })
		seen = append(seen, drainEvents(provider.EventChannel())...)
		if hasEvent(seen, openfeature.ProviderReady) || hasEvent(seen, openfeature.ProviderConfigChange) {
			t.Fatalf("stale data was reported as fresh: %v", seen)
		}
		if !provider.stale.Load() {
			t.Fatal("the provider must stay stale while the refetch is pending")
		}
		if got := server.unhinted(); got != 0 {
			t.Fatalf("unhinted refetches while pending = %d", got)
		}
		if got := provider.BooleanEvaluation(context.Background(), "enabled", false, nil); got.Value {
			t.Fatal("the old value must be served while the refetch is pending")
		}

		close(server.release)
		seen = eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
		if got := provider.BooleanEvaluation(context.Background(), "enabled", false, nil); !got.Value {
			t.Fatalf("the change was not applied; events %v", seen)
		}
		waitFor(t, func() bool { return !provider.stale.Load() })
		settled := server.hintedCount("v2")
		time.Sleep(100 * time.Millisecond)
		if server.hintedCount("v2") != settled {
			t.Fatal("the hint was refetched again after it was applied")
		}
	})
}

func TestServerProviderNewerHintSupersedesPendingHint(t *testing.T) {
	serverProviderModes(t, func(t *testing.T, local bool) {
		setHintTimings(t, 20*time.Millisecond, 5*time.Millisecond, time.Hour)
		publish := make(chan struct{})
		server := newHintServer(t, local, func(w http.ResponseWriter, r *http.Request, ticket int) {
			if ticket == 1 {
				sseHint(w, "v2")
				select {
				case <-publish:
					sseHint(w, "v3")
				case <-r.Context().Done():
				}
			}
			<-r.Context().Done()
		})
		provider := server.provider(t)
		waitFor(t, func() bool { return server.hintedCount("v2") == 4 })
		close(publish)
		eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
		waitFor(t, func() bool { return !provider.stale.Load() })
		time.Sleep(100 * time.Millisecond)
		if server.hintedCount("v2") != 4 || server.hintedCount("v3") != 1 {
			t.Fatalf("requests after superseding: v2 = %d, v3 = %d", server.hintedCount("v2"), server.hintedCount("v3"))
		}
	})
}

func TestServerProviderReconnectCarriesPendingHint(t *testing.T) {
	serverProviderModes(t, func(t *testing.T, local bool) {
		setHintTimings(t, 20*time.Millisecond, 5*time.Millisecond, 5*time.Millisecond, 5*time.Millisecond)
		drop := make(chan struct{})
		reconnected := make(chan struct{}, 8)
		server := newHintServer(t, local, func(w http.ResponseWriter, r *http.Request, ticket int) {
			if ticket == 1 {
				sseHint(w, "v2")
				select {
				case <-drop:
				case <-r.Context().Done():
				}
				return
			}
			reconnected <- struct{}{}
			<-r.Context().Done()
		})
		provider := server.provider(t)
		waitFor(t, func() bool { return server.hintedCount("v2") >= 2 })
		close(drop)
		// Several reconnects fail their hinted refetch before the version is confirmed.
		for range 3 {
			select {
			case <-reconnected:
			case <-time.After(3 * time.Second):
				t.Fatal("the stream did not reconnect")
			}
		}
		if got := server.unhinted(); got != 0 {
			t.Fatalf("the reconnect refetch dropped the pending hint (%d unhinted refetches)", got)
		}
		if seen := drainEvents(provider.EventChannel()); hasEvent(seen, openfeature.ProviderReady) || hasEvent(seen, openfeature.ProviderConfigChange) {
			t.Fatalf("stale data was reported as fresh: %v", seen)
		}
		close(server.release)
		eventsUntil(t, provider.EventChannel(), openfeature.ProviderConfigChange)
		if got := provider.BooleanEvaluation(context.Background(), "enabled", false, nil); !got.Value {
			t.Fatal("the change was not applied")
		}
	})
}
