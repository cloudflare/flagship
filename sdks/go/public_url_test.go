package flagship

import (
	"context"
	"net/http"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// With Public, a custom URL gets public access: the URL is used as given, no
// credential or stream discovery header is sent, and a 401 is not fatal.
func TestPublicCustomURL(t *testing.T) {
	setPollTimings(t, func() {
		minPollInterval, defaultPublicPollInterval, noPublicFlagsMinInterval, pollJitter = 0, 20*time.Millisecond, time.Millisecond, noJitter
	})
	credentials := func(options ClientProviderOptions) ClientProviderOptions {
		options.AuthToken = "secret"
		options.Headers = http.Header{"Authorization": {"Bearer secret"}, "X-App": {"demo"}}
		options.HeadersFactory = func(context.Context) (http.Header, error) {
			return http.Header{"Authorization": {"Bearer secret"}}, nil
		}
		options.HTTPClient = &http.Client{}
		return options
	}
	for name, test := range map[string]struct {
		options func(url string) ClientProviderOptions
		path    string
	}{
		"OFREPBaseURL": {func(url string) ClientProviderOptions {
			return ClientProviderOptions{OFREPBaseURL: url + "/flags/public", Public: true}
		}, "/flags/public/ofrep/v1/evaluate/flags"},
		"Endpoint": {func(url string) ClientProviderOptions {
			return ClientProviderOptions{Endpoint: url + "/flags/public/evaluate", Public: true}
		}, "/flags/public/ofrep/v1/evaluate/flags"},
		"credentials are not sent": {func(url string) ClientProviderOptions {
			return credentials(ClientProviderOptions{OFREPBaseURL: url + "/flags/public", Public: true})
		}, "/flags/public/ofrep/v1/evaluate/flags"},
		"AppID uses the public routes": {func(url string) ClientProviderOptions {
			return credentials(ClientProviderOptions{AppID: "app", AccountID: "acct", BaseURL: url, Public: true})
		}, publicBulkPath},
	} {
		t.Run(name, func(t *testing.T) {
			var gone atomic.Bool
			var server *apiServer
			server = newAPIServer(t, func(w http.ResponseWriter, r *http.Request) {
				if gone.Load() {
					w.WriteHeader(http.StatusUnauthorized)
					return
				}
				// A stream that is advertised anyway must not be opened.
				serveBulk(w, r, `"e1"`, "v1", []map[string]any{boolFlag("f", true)}, streamDescriptor(server, 1))
			})
			options := test.options(server.URL)
			options.StreamFallback, options.Logger = StreamFallbackPolling, &recordingLogger{}
			provider := newTestClientProvider(t, options)
			if err := provider.Init(openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
			if got := statusOf(provider); got != (ChangeDetectionStatus{Access: AccessPublic, Mode: ChangeDetectionModePolling, Fallback: true, Reason: reasonNoCredentials}) {
				t.Fatalf("status = %#v", got)
			}
			evaluate := func() openfeature.BoolResolutionDetail {
				return provider.BooleanEvaluation(context.Background(), "f", false, nil)
			}
			if !evaluate().Value {
				t.Fatal("the public flag was not evaluated")
			}

			gone.Store(true)
			if event := nextEvent(t, provider, openfeature.ProviderError); event.ErrorCode == openfeature.ProviderFatalCode {
				t.Fatalf("a public 401 was fatal: %#v", event)
			}
			if got := evaluate(); got.Value || got.ResolutionError.Error() == "" {
				t.Fatalf("the cache was not cleared: %#v", got)
			}

			gone.Store(false)
			nextEvent(t, provider, openfeature.ProviderReady)
			if !evaluate().Value {
				t.Fatal("the flag made public again was not picked up")
			}

			if server.streamAttempts() != 0 {
				t.Fatal("a stream was opened")
			}
			for _, request := range server.bulk() {
				if request.path != test.path || request.header.Get("Authorization") != "" || request.header.Get("Flagship-Event-Stream") != "" {
					t.Fatalf("request = %s %v", request.path, request.header)
				}
				if options.Headers != nil && request.header.Get("X-App") != "demo" {
					t.Fatal("other headers must still be sent")
				}
			}
		})
	}
}

func TestPublicCustomURLDefaultPollInterval(t *testing.T) {
	for _, public := range []bool{true, false} {
		provider := newTestClientProvider(t, ClientProviderOptions{OFREPBaseURL: "https://flags.example.com", Public: public, ChangeDetection: ChangeDetectionPolling, Logger: &recordingLogger{}})
		access, interval, fallback := AccessProxied, time.Duration(0), 60*time.Second
		if public {
			access, interval, fallback = AccessPublic, 30*time.Second, 30*time.Second
		}
		if provider.access != access || provider.pollInterval != interval || provider.fallbackInterval != fallback {
			t.Errorf("public=%v: access=%s poll=%s fallback=%s", public, provider.access, provider.pollInterval, provider.fallbackInterval)
		}
	}
}
