package flagship

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

func TestNewClientRequiresAppIDOrEndpoint(t *testing.T) {
	_, err := NewClient(Options{})
	if err == nil || !strings.Contains(err.Error(), `"appID" or "endpoint"`) {
		t.Fatalf("err = %v", err)
	}
}

func TestNewClientRejectsBothAppIDAndEndpoint(t *testing.T) {
	_, err := NewClient(Options{AppID: "a", AccountID: "b", Endpoint: "https://example.com/evaluate"})
	if err == nil || !strings.Contains(err.Error(), "not both") {
		t.Fatalf("err = %v", err)
	}
}

func TestNewClientRejectsAppIDWithoutAccountID(t *testing.T) {
	_, err := NewClient(Options{AppID: "a"})
	if err == nil || !strings.Contains(err.Error(), `"accountID"`) {
		t.Fatalf("err = %v", err)
	}
}

func TestNewClientRejectsInvalidEndpoint(t *testing.T) {
	_, err := NewClient(Options{Endpoint: "not-a-url"})
	if err == nil || !strings.Contains(err.Error(), "invalid endpoint URL") {
		t.Fatalf("err = %v", err)
	}
}

func TestNewClientBuildsDefaultEndpoint(t *testing.T) {
	c, err := NewClient(Options{AppID: "app-123", AccountID: "acct-456"})
	if err != nil {
		t.Fatal(err)
	}
	want := DefaultBaseURL + "/client/v4/accounts/acct-456/flagship/apps/app-123/evaluate"
	if c.Endpoint() != want {
		t.Fatalf("endpoint = %q, want %q", c.Endpoint(), want)
	}
}

func TestNewClientURLEncodesPathSegments(t *testing.T) {
	c, err := NewClient(Options{AppID: "my app", AccountID: "a/b"})
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(c.Endpoint(), "accounts/a%2Fb/flagship/apps/my%20app/evaluate") {
		t.Fatalf("endpoint = %q", c.Endpoint())
	}
}

func TestNewClientStripsTrailingSlashesOnBaseURL(t *testing.T) {
	c, err := NewClient(Options{AppID: "a", AccountID: "b", BaseURL: "https://example.com///"})
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(c.Endpoint(), "https://example.com/client/v4/") {
		t.Fatalf("endpoint = %q", c.Endpoint())
	}
}

func TestEvaluateSerializesContextIntoQuery(t *testing.T) {
	var gotQuery url.Values
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotQuery = r.URL.Query()
		writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
	}))
	defer server.Close()

	c := newTestClient(t, server.URL)
	_, err := c.Evaluate(
		context.Background(),
		"dark-mode",
		openfeature.NewEvaluationContext("u1", map[string]any{"plan": "premium"}),
	)
	if err != nil {
		t.Fatal(err)
	}

	if gotQuery.Get("flagKey") != "dark-mode" || gotQuery.Get("targetingKey") != "u1" || gotQuery.Get("plan") != "premium" {
		t.Fatalf("query = %v", gotQuery)
	}
}

func TestEvaluateSendsStructuredContextAsJSONPost(t *testing.T) {
	var method string
	var contentType string
	var authorization string
	var customHeader string
	var body struct {
		FlagKey string         `json:"flagKey"`
		Context map[string]any `json:"context"`
	}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		method = r.Method
		contentType = r.Header.Get("Content-Type")
		authorization = r.Header.Get("Authorization")
		customHeader = r.Header.Get("X-Custom-Header")
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			t.Fatal(err)
		}
		writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
	}))
	defer server.Close()

	client, err := NewClient(Options{
		Endpoint:  server.URL,
		AuthToken: "secret",
		Headers:   http.Header{"X-Custom-Header": []string{"custom"}},
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "dark-mode", openfeature.FlattenedContext{
		"targetingKey": "u1",
		"profile":      map[string]any{"account": map[string]any{"plan": "enterprise"}},
		"tags":         []any{"beta", 42, true, nil},
	})
	if err != nil {
		t.Fatal(err)
	}
	if method != http.MethodPost || contentType != "application/json" || authorization != "Bearer secret" || customHeader != "custom" || body.FlagKey != "dark-mode" {
		t.Fatalf("method = %q, contentType = %q, authorization = %q, customHeader = %q, body = %#v", method, contentType, authorization, customHeader, body)
	}
	if !reflect.DeepEqual(body.Context["tags"], []any{"beta", float64(42), true, nil}) {
		t.Fatalf("context = %#v", body.Context)
	}
}

func TestEvaluateReturnsResponse(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
	}))
	defer server.Close()

	result, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", nil)
	if err != nil {
		t.Fatal(err)
	}
	if result.FlagKey != "k" || result.Value != true || result.Variant != "on" || result.Reason != ReasonTargetingMatch {
		t.Fatalf("result = %#v", result)
	}
}

func TestEvaluate404ReturnsFlagNotFound(t *testing.T) {
	server := statusServer(http.StatusNotFound)
	defer server.Close()
	_, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeFlagNotFound)
}

func TestEvaluate400ReturnsBadRequest(t *testing.T) {
	server := statusServer(http.StatusBadRequest)
	defer server.Close()
	_, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeBadRequest)
}

func TestEvaluate500ReturnsGeneral(t *testing.T) {
	server := statusServer(http.StatusInternalServerError)
	defer server.Close()
	_, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeGeneral)
}

func TestEvaluateInvalidJSONReturnsParseError(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte("not json{"))
	}))
	defer server.Close()
	_, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeParse)
}

func TestEvaluateMissingFieldsReturnsParseError(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = w.Write([]byte(`{"flagKey":"k"}`))
	}))
	defer server.Close()
	_, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeParse)
}

func TestEvaluateNetworkErrorReturnsNetworkError(t *testing.T) {
	client, err := NewClient(Options{
		Endpoint:       "https://api.example.com/evaluate",
		HTTPClient:     &http.Client{Transport: roundTripFunc(func(*http.Request) (*http.Response, error) { return nil, errors.New("boom") })},
		DisableRetries: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeNetwork)
}

func TestEvaluateTimeoutReturnsTimeoutError(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		time.Sleep(50 * time.Millisecond)
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{Endpoint: server.URL, Timeout: time.Millisecond, DisableRetries: true})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeTimeout)
}

func TestEvaluateInvalidContextReturnsBeforeFetch(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	profile := map[string]any{}
	profile["self"] = profile
	_, err := newTestClient(t, server.URL).EvaluateFlat(context.Background(), "k", openfeature.FlattenedContext{"profile": profile})
	requireFlagshipErrorCode(t, err, ErrorCodeInvalidContext)
	if calls.Load() != 0 {
		t.Fatalf("server calls = %d, want 0", calls.Load())
	}
}

func TestAuthTokenSetsBearerHeader(t *testing.T) {
	var authorization string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		authorization = r.Header.Get("Authorization")
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{Endpoint: server.URL, AuthToken: "secret", DisableRetries: true})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	if err != nil {
		t.Fatal(err)
	}
	if authorization != "Bearer secret" {
		t.Fatalf("authorization = %q", authorization)
	}
}

func TestHeadersFactoryIsInvokedPerRequest(t *testing.T) {
	var calls atomic.Int32
	var customHeader string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		customHeader = r.Header.Get("X-Custom")
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{
		Endpoint: server.URL,
		HeadersFactory: func(context.Context) (http.Header, error) {
			calls.Add(1)
			return http.Header{"X-Custom": []string{"value"}}, nil
		},
		DisableRetries: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	_, _ = client.EvaluateFlat(context.Background(), "k", nil)
	_, _ = client.EvaluateFlat(context.Background(), "k", nil)

	if calls.Load() != 2 || customHeader != "value" {
		t.Fatalf("calls = %d, custom = %q", calls.Load(), customHeader)
	}
}

func TestHeadersFactoryMergedWithAuthToken(t *testing.T) {
	var got http.Header
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got = r.Header.Clone()
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{
		Endpoint:       server.URL,
		AuthToken:      "secret",
		HeadersFactory: func(context.Context) (http.Header, error) { return http.Header{"X-Custom": []string{"value"}}, nil },
		DisableRetries: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	if err != nil {
		t.Fatal(err)
	}
	if got.Get("Authorization") != "Bearer secret" || got.Get("X-Custom") != "value" {
		t.Fatalf("headers = %#v", got)
	}
}

func TestHeadersFactoryOverridesAuthToken(t *testing.T) {
	var authorization string
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		authorization = r.Header.Get("Authorization")
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{
		Endpoint:  server.URL,
		AuthToken: "secret",
		HeadersFactory: func(context.Context) (http.Header, error) {
			return http.Header{"Authorization": []string{"Basic abc"}}, nil
		},
		DisableRetries: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	if err != nil {
		t.Fatal(err)
	}
	if authorization != "Basic abc" {
		t.Fatalf("authorization = %q", authorization)
	}
}

func TestRetriesOnTransientError(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) == 1 {
			http.Error(w, "server error", http.StatusInternalServerError)
			return
		}
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{Endpoint: server.URL, Retries: 1, RetryDelay: 0})
	if err != nil {
		t.Fatal(err)
	}
	result, err := client.EvaluateFlat(context.Background(), "k", nil)
	if err != nil {
		t.Fatal(err)
	}
	if result.Value != true || calls.Load() != 2 {
		t.Fatalf("result = %#v calls = %d", result, calls.Load())
	}
}

func TestStructuredContextRetriesWithTheSameBody(t *testing.T) {
	var bodies [][]byte
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, err := io.ReadAll(r.Body)
		if err != nil {
			t.Fatal(err)
		}
		bodies = append(bodies, body)
		if len(bodies) == 1 {
			http.Error(w, "server error", http.StatusInternalServerError)
			return
		}
		writeEvaluationResponse(w, true, "on", "DEFAULT")
	}))
	defer server.Close()

	client, err := NewClient(Options{Endpoint: server.URL, Retries: 1, RetryDelay: 0})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", openfeature.FlattenedContext{"tags": []string{"beta"}})
	if err != nil {
		t.Fatal(err)
	}
	if len(bodies) != 2 || !bytes.Equal(bodies[0], bodies[1]) {
		t.Fatalf("bodies = %q", bodies)
	}
}

func Test404IsNotRetried(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		http.NotFound(w, r)
	}))
	defer server.Close()

	client, err := NewClient(Options{Endpoint: server.URL, Retries: 2, RetryDelay: 0})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeFlagNotFound)
	if calls.Load() != 1 {
		t.Fatalf("calls = %d, want 1", calls.Load())
	}
}

func Test400IsNotRetried(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		http.Error(w, "bad request", http.StatusBadRequest)
	}))
	defer server.Close()

	client, err := NewClient(Options{Endpoint: server.URL, Retries: 2, RetryDelay: 0})
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.EvaluateFlat(context.Background(), "k", nil)
	requireFlagshipErrorCode(t, err, ErrorCodeBadRequest)
	if calls.Load() != 1 {
		t.Fatalf("calls = %d, want 1", calls.Load())
	}
}

func TestRetriesCappedAtMax(t *testing.T) {
	c, err := NewClient(Options{AppID: "a", AccountID: "b", Retries: 999})
	if err != nil {
		t.Fatal(err)
	}
	if c.Retries() != 10 {
		t.Fatalf("retries = %d, want 10", c.Retries())
	}
}

func TestRetryDelayCappedAtMax(t *testing.T) {
	c, err := NewClient(Options{AppID: "a", AccountID: "b", RetryDelay: 999 * time.Second})
	if err != nil {
		t.Fatal(err)
	}
	if c.RetryDelay() != 30*time.Second {
		t.Fatalf("retry delay = %s", c.RetryDelay())
	}
}

const limitBody = `{"success":false,"error":"Account usage limit reached","errorCode":"GENERAL","code":10057}`

// limitServer answers 429 with the given Retry-After (omitted when empty) for
// the first `limited` requests, then succeeds. A negative `limited` never
// succeeds.
func limitServer(retryAfter string, body string, limited int32) (*httptest.Server, *atomic.Int32) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if n := calls.Add(1); limited >= 0 && n > limited {
			writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
			return
		}
		if retryAfter != "" {
			w.Header().Set("Retry-After", retryAfter)
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusTooManyRequests)
		_, _ = w.Write([]byte(body))
	}))
	return server, &calls
}

// fakeClock replaces the client's clock so tests can move time forward.
type fakeClock struct{ now time.Time }

func newLimitClient(t *testing.T, endpoint string, options Options) (*FlagshipClient, *fakeClock) {
	t.Helper()
	options.Endpoint = endpoint
	client, err := NewClient(options)
	if err != nil {
		t.Fatal(err)
	}
	clock := &fakeClock{now: time.Date(2030, 1, 1, 0, 0, 0, 0, time.UTC)}
	client.now = func() time.Time { return clock.now }
	return client, clock
}

func requireRateLimited(t *testing.T, err error, message string) *Error {
	t.Helper()
	requireFlagshipErrorCode(t, err, ErrorCodeGeneral)
	flagshipErr, _ := asFlagshipError(err)
	if flagshipErr.Error() != message {
		t.Fatalf("message = %q, want %q", flagshipErr.Error(), message)
	}
	if flagshipErr.StatusCode != http.StatusTooManyRequests {
		t.Fatalf("status = %d, want 429", flagshipErr.StatusCode)
	}
	return flagshipErr
}

func Test429WithLongRetryAfterIsNotRetried(t *testing.T) {
	server, calls := limitServer("3600", limitBody, -1)
	defer server.Close()
	client, _ := newLimitClient(t, server.URL, Options{Retries: 3, RetryDelay: time.Millisecond})

	_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})

	flagshipErr := requireRateLimited(t, err, "10057: Account usage limit reached")
	if flagshipErr.RetryAfter != time.Hour {
		t.Fatalf("RetryAfter = %s, want 1h", flagshipErr.RetryAfter)
	}
	if calls.Load() != 1 {
		t.Fatalf("calls = %d, want 1", calls.Load())
	}
}

func Test429WithShortRetryAfterIsStillRetried(t *testing.T) {
	// Retry-After of one second equals the default retry delay.
	server, calls := limitServer("1", limitBody, -1)
	defer server.Close()
	client, _ := newLimitClient(t, server.URL, Options{Retries: 1})

	_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})

	flagshipErr := requireRateLimited(t, err, "HTTP 429: 429 Too Many Requests")
	if flagshipErr.RetryAfter != 0 {
		t.Fatalf("RetryAfter = %s, want 0", flagshipErr.RetryAfter)
	}
	if calls.Load() != 2 {
		t.Fatalf("calls = %d, want 2", calls.Load())
	}
}

func Test429WithoutUsableRetryAfterIsUnchanged(t *testing.T) {
	for name, retryAfter := range map[string]string{
		"missing":          "",
		"unparsable":       "soon",
		"negative":         "-5",
		"fractional":       "3600.5",
		"date without GMT": "2030-01-01T02:00:00Z",
		"date in the past": "Mon, 31 Dec 2029 23:00:00 GMT",
	} {
		t.Run(name, func(t *testing.T) {
			server, calls := limitServer(retryAfter, limitBody, -1)
			defer server.Close()
			client, _ := newLimitClient(t, server.URL, Options{Retries: 1, RetryDelay: time.Millisecond})

			_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
			requireRateLimited(t, err, "HTTP 429: 429 Too Many Requests")
			_, _ = client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})

			// Two attempts per call, and the second call was not skipped.
			if calls.Load() != 4 {
				t.Fatalf("calls = %d, want 4", calls.Load())
			}
		})
	}
}

func TestRequestsAreSkippedUntilRetryAfterPasses(t *testing.T) {
	server, calls := limitServer("3600", limitBody, 1)
	defer server.Close()
	client, clock := newLimitClient(t, server.URL, Options{})

	_, first := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
	requireRateLimited(t, first, "10057: Account usage limit reached")

	clock.now = clock.now.Add(time.Hour - time.Second)
	_, skipped := client.Evaluate(context.Background(), "other", openfeature.NewEvaluationContext("user-1", nil))
	if skipped != first {
		t.Fatalf("skipped = %v, want the first error", skipped)
	}
	if calls.Load() != 1 {
		t.Fatalf("calls = %d, want 1", calls.Load())
	}

	clock.now = clock.now.Add(time.Second)
	result, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
	if err != nil || result.Value != true {
		t.Fatalf("result = %#v, err = %v", result, err)
	}
	if calls.Load() != 2 {
		t.Fatalf("calls = %d, want 2", calls.Load())
	}
}

func Test429PassesServerMessageThrough(t *testing.T) {
	for name, tc := range map[string]struct{ body, want string }{
		"prefixes the numeric code":        {limitBody, "10057: Account usage limit reached"},
		"code already in the message":      {`{"error":"10057: Account usage limit reached","code":10057}`, "10057: Account usage limit reached"},
		"message without a code":           {`{"error":"Account usage limit reached","errorCode":"GENERAL"}`, "Account usage limit reached"},
		"errorDetails":                     {`{"errorDetails":"Account usage limit reached","errorCode":"GENERAL"}`, "Account usage limit reached"},
		"non-numeric code":                 {`{"error":"Account usage limit reached","code":"10057"}`, "Account usage limit reached"},
		"status when there is no message":  {`{"code":10057}`, "HTTP 429: 429 Too Many Requests"},
		"status when the body is not JSON": {`limit`, "HTTP 429: 429 Too Many Requests"},
	} {
		t.Run(name, func(t *testing.T) {
			server, _ := limitServer("3600", tc.body, -1)
			defer server.Close()
			client, _ := newLimitClient(t, server.URL, Options{})

			_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
			requireRateLimited(t, err, tc.want)
		})
	}
}

func Test429AcceptsHTTPDateRetryAfter(t *testing.T) {
	server, calls := limitServer("Tue, 01 Jan 2030 02:00:00 GMT", limitBody, 1)
	defer server.Close()
	client, clock := newLimitClient(t, server.URL, Options{})

	_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
	if flagshipErr := requireRateLimited(t, err, "10057: Account usage limit reached"); flagshipErr.RetryAfter != 2*time.Hour {
		t.Fatalf("RetryAfter = %s, want 2h", flagshipErr.RetryAfter)
	}

	clock.now = clock.now.Add(2*time.Hour - time.Second)
	if _, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{}); err == nil {
		t.Fatal("expected the evaluation to be skipped")
	}
	if calls.Load() != 1 {
		t.Fatalf("calls = %d, want 1", calls.Load())
	}

	clock.now = clock.now.Add(time.Second)
	if _, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	if calls.Load() != 2 {
		t.Fatalf("calls = %d, want 2", calls.Load())
	}
}

func Test429RetryAfterIsCappedAt24Hours(t *testing.T) {
	for _, retryAfter := range []string{"99999999999", "99999999999999999999999999"} {
		t.Run(retryAfter, func(t *testing.T) {
			server, _ := limitServer(retryAfter, limitBody, 1)
			defer server.Close()
			client, clock := newLimitClient(t, server.URL, Options{})

			_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
			if flagshipErr := requireRateLimited(t, err, "10057: Account usage limit reached"); flagshipErr.RetryAfter != 24*time.Hour {
				t.Fatalf("RetryAfter = %s, want 24h", flagshipErr.RetryAfter)
			}

			clock.now = clock.now.Add(24 * time.Hour)
			if _, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{}); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestOtherStatusWithRetryAfterIsUnchanged(t *testing.T) {
	var calls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls.Add(1)
		w.Header().Set("Retry-After", "3600")
		http.Error(w, "unavailable", http.StatusServiceUnavailable)
	}))
	defer server.Close()
	client, _ := newLimitClient(t, server.URL, Options{Retries: 1, RetryDelay: time.Millisecond})

	_, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
	requireFlagshipErrorCode(t, err, ErrorCodeGeneral)
	if flagshipErr, _ := asFlagshipError(err); flagshipErr.RetryAfter != 0 || flagshipErr.Error() != "HTTP 503: 503 Service Unavailable" {
		t.Fatalf("err = %#v", flagshipErr)
	}
	_, _ = client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{})
	if calls.Load() != 4 {
		t.Fatalf("calls = %d, want 4", calls.Load())
	}
}

func TestLimitedDefinitionsRequestDoesNotPauseEvaluations(t *testing.T) {
	var definitionsCalls, evaluateCalls atomic.Int32
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasSuffix(r.URL.Path, "/definitions") {
			definitionsCalls.Add(1)
			w.Header().Set("Retry-After", "3600")
			w.WriteHeader(http.StatusTooManyRequests)
			_, _ = w.Write([]byte(limitBody))
			return
		}
		evaluateCalls.Add(1)
		writeEvaluationResponse(w, true, "on", "TARGETING_MATCH")
	}))
	defer server.Close()
	client, _ := newLimitClient(t, server.URL+"/evaluate", Options{Retries: 3, RetryDelay: time.Millisecond})

	_, err := client.fetchDefinitions(context.Background(), "")
	requireRateLimited(t, err, "10057: Account usage limit reached")
	if definitionsCalls.Load() != 1 {
		t.Fatalf("definitions calls = %d, want 1", definitionsCalls.Load())
	}

	if _, err := client.Evaluate(context.Background(), "k", openfeature.EvaluationContext{}); err != nil {
		t.Fatal(err)
	}
	if evaluateCalls.Load() != 1 {
		t.Fatalf("evaluate calls = %d, want 1", evaluateCalls.Load())
	}
}

func newTestClient(t *testing.T, endpoint string) *FlagshipClient {
	t.Helper()
	c, err := NewClient(Options{Endpoint: endpoint, DisableRetries: true})
	if err != nil {
		t.Fatal(err)
	}
	return c
}

func statusServer(status int) *httptest.Server {
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Error(w, http.StatusText(status), status)
	}))
}

func writeEvaluationResponse(w http.ResponseWriter, value any, variant string, reason string) {
	w.Header().Set("Content-Type", "application/json")
	_, _ = w.Write([]byte(`{"flagKey":"k","value":` + jsonLiteral(value) + `,"variant":"` + variant + `","reason":"` + reason + `"}`))
}

func jsonLiteral(value any) string {
	b, err := json.Marshal(value)
	if err != nil {
		panic(err)
	}
	return string(b)
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) {
	return f(r)
}

func requireFlagshipErrorCode(t *testing.T, err error, code ErrorCode) {
	t.Helper()
	var flagshipErr *Error
	if !errors.As(err, &flagshipErr) {
		t.Fatalf("err = %T %v, want *Error", err, err)
	}
	if flagshipErr.Code != code {
		t.Fatalf("error code = %s, want %s (err: %v)", flagshipErr.Code, code, err)
	}
}
