package flagship

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"sync/atomic"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

// FlagshipClient evaluates flags through the Flagship HTTP API.
type FlagshipClient struct {
	endpoint            string
	definitionsEndpoint string
	access              AccessMode
	httpClient          *http.Client
	timeout             time.Duration
	retries             int
	retryDelay          time.Duration
	authToken           string
	headers             http.Header
	headersFactory      HeaderFactory
	// publicBlockedUntil (Unix nanoseconds) and publicBlockedStatus record a
	// Retry-After from the public single-flag endpoint.
	publicBlockedUntil  atomic.Int64
	publicBlockedStatus atomic.Int32
}

// terminalError marks a response that must not be retried within the same
// evaluation. fetchWithRetry returns the wrapped error.
type terminalError struct{ error }

func (e terminalError) Unwrap() error { return e.error }

type evaluationRequest struct {
	method       string
	url          string
	body         []byte
	extraHeaders http.Header
}

// NewClient constructs a Flagship HTTP client.
func NewClient(options Options) (*FlagshipClient, error) {
	return newClient(options, resolveAccess(options))
}

func newClient(options Options, access AccessMode) (*FlagshipClient, error) {
	endpoint, err := resolveEndpoint(options, access)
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

	definitionsEndpoint := tryResolveDefinitionsEndpoint(options)
	if access == AccessPublic {
		// Flag definitions are never public.
		definitionsEndpoint = ""
	}

	return &FlagshipClient{
		endpoint:            endpoint,
		definitionsEndpoint: definitionsEndpoint,
		access:              access,
		httpClient:          httpClient,
		timeout:             timeout,
		retries:             retries,
		retryDelay:          retryDelay,
		authToken:           options.AuthToken,
		headers:             cloneHeader(options.Headers),
		headersFactory:      options.HeadersFactory,
	}, nil
}

// Access returns the client's access mode. Without credentials, a client built
// from AppID and AccountID is public: it calls the public endpoint, which only
// evaluates flags marked public.
func (c *FlagshipClient) Access() AccessMode {
	return c.access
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
func (c *FlagshipClient) EvaluateFlat(ctx context.Context, flagKey string, flatCtx openfeature.FlattenedContext) (EvaluationResponse, error) {
	request, err := c.buildRequest(flagKey, flatCtx)
	if err != nil {
		return EvaluationResponse{}, err
	}
	if c.access != AccessPublic {
		return c.fetchWithRetry(ctx, request)
	}
	if wait := time.Until(time.Unix(0, c.publicBlockedUntil.Load())); wait > 0 {
		status := int(c.publicBlockedStatus.Load())
		return EvaluationResponse{}, newError(ErrorCodeGeneral, fmt.Sprintf("HTTP %d: public evaluation is unavailable; retrying in %d s", status, retryAfterSeconds(wait)), status, nil)
	}
	return fetchWithRetry(ctx, c, request, "", c.parsePublicResponse)
}

// parsePublicResponse reads a response from the public single-flag endpoint.
// It answers 401 for a flag that is private or missing as well as for an app
// with no public flags, so that callers cannot probe for flags: all of those
// are FLAG_NOT_FOUND. The endpoint is rate limited per address and can be
// switched off, so a 429 or 503 is not retried within the evaluation, and
// while a Retry-After lasts (capped at five minutes) evaluations fail without
// sending a request.
func (c *FlagshipClient) parsePublicResponse(resp *http.Response) (EvaluationResponse, error) {
	switch resp.StatusCode {
	case http.StatusUnauthorized, http.StatusForbidden:
		return EvaluationResponse{}, newError(ErrorCodeFlagNotFound, publicFlagNotFoundMessage, resp.StatusCode, nil)
	case http.StatusTooManyRequests, http.StatusServiceUnavailable:
		if wait := min(parseRetryAfter(resp.Header.Get("Retry-After"), time.Now()), maxPollBackoff); wait > 0 {
			c.publicBlockedStatus.Store(int32(resp.StatusCode))
			c.publicBlockedUntil.Store(time.Now().Add(wait).UnixNano())
		}
		return EvaluationResponse{}, terminalError{newError(ErrorCodeGeneral, fmt.Sprintf("HTTP %d: %s", resp.StatusCode, resp.Status), resp.StatusCode, nil)}
	}
	return parseResponse(resp)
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
	if c.access != AccessPublic && c.authToken != "" && headers.Get("Authorization") == "" {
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
	if c.access == AccessPublic {
		// Public access never sends credentials, whatever was configured.
		headers.Del("Authorization")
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

func resolveEndpoint(options Options, access AccessMode) (string, error) {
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

	// Without credentials only the public routes answer.
	route := "evaluate"
	if access == AccessPublic {
		route = "public/evaluate"
	}
	resolved := fmt.Sprintf(
		"%s/client/v4/accounts/%s/flagship/apps/%s/%s",
		baseURL,
		url.PathEscape(options.AccountID),
		url.PathEscape(options.AppID),
		route,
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

func isRetryable(err error) bool {
	flagshipErr, ok := asFlagshipError(err)
	if !ok {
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
