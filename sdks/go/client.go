package flagship

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// FlagshipClient evaluates flags through the Flagship HTTP API.
type FlagshipClient struct {
	endpoint            string
	definitionsEndpoint string
	httpClient          *http.Client
	timeout             time.Duration
	retries             int
	retryDelay          time.Duration
	authToken           string
	headers             http.Header
	headersFactory      HeaderFactory
	now                 func() time.Time

	// rateLimit is set while the server has asked, with a 429 and a long
	// Retry-After, to stop sending evaluations.
	rateLimitMu sync.Mutex
	rateLimit   *rateLimit
}

type rateLimit struct {
	until time.Time
	err   *Error
}

type evaluationRequest struct {
	method string
	url    string
	body   []byte
}

// NewClient constructs a Flagship HTTP client.
func NewClient(options Options) (*FlagshipClient, error) {
	endpoint, err := resolveEndpoint(options)
	if err != nil {
		return nil, err
	}

	timeout := options.Timeout
	if timeout == 0 {
		timeout = defaultTimeout
	}
	if timeout < 0 {
		timeout = 0
	}

	retries := options.Retries
	if options.DisableRetries {
		retries = 0
	} else if retries < 0 {
		retries = 0
	} else if retries == 0 {
		retries = defaultRetries
	}
	if retries > maxRetries {
		retries = maxRetries
	}

	retryDelay := options.RetryDelay
	if retryDelay == 0 {
		retryDelay = defaultRetryDelay
	}
	if retryDelay < 0 {
		retryDelay = 0
	}
	if retryDelay > maxRetryDelay {
		retryDelay = maxRetryDelay
	}

	httpClient := options.HTTPClient
	if httpClient == nil {
		httpClient = http.DefaultClient
	}

	return &FlagshipClient{
		endpoint:            endpoint,
		definitionsEndpoint: tryResolveDefinitionsEndpoint(options),
		httpClient:          httpClient,
		timeout:             timeout,
		retries:             retries,
		retryDelay:          retryDelay,
		authToken:           options.AuthToken,
		headers:             cloneHeader(options.Headers),
		headersFactory:      options.HeadersFactory,
		now:                 time.Now,
	}, nil
}

// Endpoint returns the resolved evaluation endpoint.
func (c *FlagshipClient) Endpoint() string {
	return c.endpoint
}

// Retries returns the configured retry attempts after capping.
func (c *FlagshipClient) Retries() int {
	return c.retries
}

// RetryDelay returns the configured retry delay after capping.
func (c *FlagshipClient) RetryDelay() time.Duration {
	return c.retryDelay
}

// Evaluate evaluates a flag using an OpenFeature EvaluationContext.
func (c *FlagshipClient) Evaluate(ctx context.Context, flagKey string, evalCtx openfeature.EvaluationContext) (EvaluationResponse, error) {
	flatCtx := openfeature.FlattenedContext{}
	if targetingKey := evalCtx.TargetingKey(); targetingKey != "" {
		flatCtx[openfeature.TargetingKey] = targetingKey
	}
	for key, value := range evalCtx.Attributes() {
		flatCtx[key] = value
	}
	return c.EvaluateFlat(ctx, flagKey, flatCtx)
}

// EvaluateFlat evaluates a flag using the flattened context passed to
// OpenFeature providers.
//
// A 429 response whose Retry-After is longer than the retry delay is final: it
// is not retried, and until that time passes evaluations return the same error
// without sending a request.
func (c *FlagshipClient) EvaluateFlat(ctx context.Context, flagKey string, flatCtx openfeature.FlattenedContext) (EvaluationResponse, error) {
	request, err := c.buildRequest(flagKey, flatCtx)
	if err != nil {
		return EvaluationResponse{}, err
	}
	if err := c.rateLimited(); err != nil {
		return EvaluationResponse{}, err
	}
	response, err := c.fetchWithRetry(ctx, request)
	if flagshipErr, ok := asFlagshipError(err); ok && flagshipErr.RetryAfter > 0 {
		c.rateLimitMu.Lock()
		c.rateLimit = &rateLimit{until: c.now().Add(flagshipErr.RetryAfter), err: flagshipErr}
		c.rateLimitMu.Unlock()
	}
	return response, err
}

// rateLimited returns the remembered 429 error while its Retry-After has not
// passed.
func (c *FlagshipClient) rateLimited() error {
	c.rateLimitMu.Lock()
	defer c.rateLimitMu.Unlock()
	if c.rateLimit == nil {
		return nil
	}
	if c.now().Before(c.rateLimit.until) {
		return c.rateLimit.err
	}
	c.rateLimit = nil
	return nil
}

func (c *FlagshipClient) buildRequest(flagKey string, flatCtx openfeature.FlattenedContext) (evaluationRequest, error) {
	normalized, err := normalizeContext(flatCtx)
	if err != nil {
		return evaluationRequest{}, err
	}
	if normalized.requiresPost {
		body, err := json.Marshal(struct {
			FlagKey string         `json:"flagKey"`
			Context map[string]any `json:"context"`
		}{FlagKey: flagKey, Context: normalized.values})
		if err != nil {
			return evaluationRequest{}, newError(ErrorCodeInvalidContext, fmt.Sprintf("failed to serialize evaluation context: %v", err), 0, err)
		}
		return evaluationRequest{method: http.MethodPost, url: c.endpoint, body: body}, nil
	}

	u, err := url.Parse(c.endpoint)
	if err != nil {
		return evaluationRequest{}, newError(ErrorCodeGeneral, fmt.Sprintf("invalid endpoint URL: %s", c.endpoint), 0, err)
	}
	params, err := contextToQueryParams(flatCtx)
	if err != nil {
		return evaluationRequest{}, err
	}
	params.Set("flagKey", flagKey)
	u.RawQuery = params.Encode()
	return evaluationRequest{method: http.MethodGet, url: u.String()}, nil
}

func (c *FlagshipClient) fetchWithRetry(ctx context.Context, request evaluationRequest) (EvaluationResponse, error) {
	return fetchWithRetry(ctx, c, request, "", parseResponse)
}

func (c *FlagshipClient) requestHeaders(ctx context.Context) (http.Header, error) {
	headers := cloneHeader(c.headers)
	if c.authToken != "" && headers.Get("Authorization") == "" {
		headers.Set("Authorization", "Bearer "+c.authToken)
	}

	if c.headersFactory != nil {
		dynamicHeaders, err := c.headersFactory(ctx)
		if err != nil {
			return nil, newError(ErrorCodeGeneral, fmt.Sprintf("headers factory failed: %v", err), 0, err)
		}
		for key, values := range dynamicHeaders {
			headers.Del(key)
			for _, value := range values {
				headers.Add(key, value)
			}
		}
	}

	return headers, nil
}

func parseResponse(resp *http.Response) (EvaluationResponse, error) {
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return EvaluationResponse{}, newError(ErrorCodeNetwork, fmt.Sprintf("failed to read response body: %v", err), resp.StatusCode, err)
	}

	switch {
	case resp.StatusCode == http.StatusNotFound:
		return EvaluationResponse{}, newError(ErrorCodeFlagNotFound, errorDetail(body, resp.Status), resp.StatusCode, nil)
	case resp.StatusCode == http.StatusBadRequest:
		return EvaluationResponse{}, newError(ErrorCodeBadRequest, errorDetail(body, resp.Status), resp.StatusCode, nil)
	case resp.StatusCode >= http.StatusBadRequest:
		return EvaluationResponse{}, newError(ErrorCodeGeneral, fmt.Sprintf("HTTP %d: %s", resp.StatusCode, resp.Status), resp.StatusCode, nil)
	}

	decoder := json.NewDecoder(bytes.NewReader(body))
	decoder.UseNumber()

	var raw map[string]json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return EvaluationResponse{}, newError(ErrorCodeParse, fmt.Sprintf("invalid JSON response: %v", err), resp.StatusCode, err)
	}

	flagKeyRaw, ok := raw["flagKey"]
	if !ok {
		return EvaluationResponse{}, newError(ErrorCodeParse, "invalid response format from Flagship API", resp.StatusCode, nil)
	}
	valueRaw, ok := raw["value"]
	if !ok {
		return EvaluationResponse{}, newError(ErrorCodeParse, "invalid response format from Flagship API", resp.StatusCode, nil)
	}

	var flagKey string
	if err := json.Unmarshal(flagKeyRaw, &flagKey); err != nil {
		return EvaluationResponse{}, newError(ErrorCodeParse, "invalid response format from Flagship API", resp.StatusCode, err)
	}

	valueDecoder := json.NewDecoder(bytes.NewReader(valueRaw))
	valueDecoder.UseNumber()
	var value any
	if err := valueDecoder.Decode(&value); err != nil {
		return EvaluationResponse{}, newError(ErrorCodeParse, fmt.Sprintf("invalid response value: %v", err), resp.StatusCode, err)
	}

	var variant string
	if variantRaw, ok := raw["variant"]; ok {
		if err := json.Unmarshal(variantRaw, &variant); err != nil {
			return EvaluationResponse{}, newError(ErrorCodeParse, "invalid response variant", resp.StatusCode, err)
		}
	}

	reason := ReasonDefault
	if reasonRaw, ok := raw["reason"]; ok {
		var reasonString string
		if err := json.Unmarshal(reasonRaw, &reasonString); err != nil {
			return EvaluationResponse{}, newError(ErrorCodeParse, "invalid response reason", resp.StatusCode, err)
		}
		reason = EvaluationReason(reasonString)
	}

	var metadata map[string]any
	if metadataRaw, ok := raw["metadata"]; ok {
		metadataDecoder := json.NewDecoder(bytes.NewReader(metadataRaw))
		metadataDecoder.UseNumber()
		// Malformed metadata is dropped rather than failing the evaluation.
		if err := metadataDecoder.Decode(&metadata); err != nil {
			metadata = nil
		}
	}

	return EvaluationResponse{
		FlagKey:  flagKey,
		Value:    value,
		Variant:  variant,
		Reason:   reason,
		Metadata: metadata,
	}, nil
}

func resolveEndpoint(options Options) (string, error) {
	if options.AppID != "" && options.Endpoint != "" {
		return "", fmt.Errorf(`Flagship: provide either "appID" or "endpoint", not both`)
	}
	if options.AppID == "" && options.Endpoint == "" {
		return "", fmt.Errorf(`Flagship: either "appID" or "endpoint" is required`)
	}

	if options.Endpoint != "" {
		u, err := url.Parse(options.Endpoint)
		if err != nil || u.Scheme == "" || u.Host == "" {
			return "", fmt.Errorf("Flagship: invalid endpoint URL: %s", options.Endpoint)
		}
		return options.Endpoint, nil
	}

	if options.AccountID == "" {
		return "", fmt.Errorf(`Flagship: "accountID" is required when using "appID"`)
	}

	baseURL := options.BaseURL
	if baseURL == "" {
		baseURL = DefaultBaseURL
	}
	baseURL = strings.TrimRight(baseURL, "/")

	resolved := fmt.Sprintf(
		"%s/client/v4/accounts/%s/flagship/apps/%s/evaluate",
		baseURL,
		url.PathEscape(options.AccountID),
		url.PathEscape(options.AppID),
	)

	u, err := url.Parse(resolved)
	if err != nil || u.Scheme == "" || u.Host == "" {
		return "", fmt.Errorf("Flagship: resolved endpoint is not a valid URL: %s", resolved)
	}
	return resolved, nil
}

func errorDetail(body []byte, fallback string) string {
	if len(body) == 0 {
		return fallback
	}

	var data struct {
		ErrorDetails any `json:"errorDetails"`
	}
	if err := json.Unmarshal(body, &data); err == nil && data.ErrorDetails != nil {
		return fmt.Sprint(data.ErrorDetails)
	}

	text := strings.TrimSpace(string(body))
	if text != "" {
		return text
	}
	return fallback
}

// rateLimitError returns a final error for a 429 that asks for a longer wait
// than the client retries after, such as an account usage limit that resets in
// hours. Retrying cannot help, so the error carries the server's own message.
// It returns nil for every other response and leaves the body unread.
func (c *FlagshipClient) rateLimitError(resp *http.Response) *Error {
	if resp.StatusCode != http.StatusTooManyRequests {
		return nil
	}
	retryAfter, ok := parseRetryAfter(resp.Header.Get("Retry-After"), c.now())
	if !ok || retryAfter <= c.retryDelay {
		return nil
	}
	body, _ := io.ReadAll(resp.Body)
	message := rateLimitMessage(body)
	if message == "" {
		message = fmt.Sprintf("HTTP %d: %s", resp.StatusCode, resp.Status)
	}
	flagshipErr := newError(ErrorCodeGeneral, message, resp.StatusCode, nil)
	flagshipErr.RetryAfter = retryAfter
	return flagshipErr
}

// parseRetryAfter parses a Retry-After header, either delta-seconds or an HTTP
// date, into a wait from now capped at maxRetryAfter. It reports false when
// the header is missing or malformed.
func parseRetryAfter(value string, now time.Time) (time.Duration, bool) {
	value = strings.TrimSpace(value)
	if value == "" {
		return 0, false
	}
	if strings.Trim(value, "0123456789") == "" {
		seconds, err := strconv.ParseInt(value, 10, 64)
		if err != nil || seconds > int64(maxRetryAfter/time.Second) {
			return maxRetryAfter, true
		}
		return time.Duration(seconds) * time.Second, true
	}
	when, err := http.ParseTime(value)
	if err != nil {
		return 0, false
	}
	return min(when.Sub(now), maxRetryAfter), true
}

// rateLimitMessage returns the server's message, prefixed with its numeric
// code unless the message already starts with it.
func rateLimitMessage(body []byte) string {
	var data map[string]any
	decoder := json.NewDecoder(bytes.NewReader(body))
	decoder.UseNumber()
	if err := decoder.Decode(&data); err != nil {
		return ""
	}
	candidates := []any{data["errorMessage"], data["errorDetails"], data["error"]}
	if list, ok := data["errors"].([]any); ok && len(list) > 0 {
		if first, ok := list[0].(map[string]any); ok {
			candidates = append(candidates, first["message"])
		}
	}
	message := ""
	for _, candidate := range candidates {
		if text, ok := candidate.(string); ok {
			message = text
			break
		}
	}
	code, ok := data["code"].(json.Number)
	if message == "" || !ok {
		return message
	}
	if _, err := code.Int64(); err != nil {
		return message
	}
	prefix := code.String() + ": "
	if strings.HasPrefix(message, prefix) {
		return message
	}
	return prefix + message
}

func isRetryable(err error) bool {
	flagshipErr, ok := asFlagshipError(err)
	if !ok {
		return false
	}
	if flagshipErr.RetryAfter > 0 {
		return false
	}
	switch flagshipErr.Code {
	case ErrorCodeFlagNotFound, ErrorCodeBadRequest, ErrorCodeParse, ErrorCodeInvalidContext:
		return false
	default:
		return true
	}
}

func sleepWithContext(ctx context.Context, delay time.Duration) error {
	if delay <= 0 {
		return nil
	}
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-timer.C:
		return nil
	case <-ctx.Done():
		return newError(ErrorCodeGeneral, ctx.Err().Error(), 0, ctx.Err())
	}
}

func cloneHeader(headers http.Header) http.Header {
	clone := http.Header{}
	for key, values := range headers {
		copied := make([]string, len(values))
		copy(copied, values)
		clone[key] = copied
	}
	return clone
}
