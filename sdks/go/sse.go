package flagship

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/rand"
	"net/http"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/open-feature/go-sdk/openfeature"
)

type eventStreamDescriptor struct {
	Type     string `json:"type"`
	URL      string `json:"url"`
	Endpoint *struct {
		RequestURI string `json:"requestUri"`
		Origin     string `json:"origin"`
	} `json:"endpoint"`
	InactivityDelaySec int `json:"inactivityDelaySec"`
}

type configurationHint struct {
	Type         string          `json:"type"`
	ETag         string          `json:"etag"`
	LastModified json.RawMessage `json:"lastModified"`
}

func streamURL(descriptors []eventStreamDescriptor, base string) (string, error) {
	urls := streamURLs(descriptors, base)
	if len(urls) == 0 {
		return "", errors.New("no usable configuration stream")
	}
	return urls[0], nil
}

// streamURLs resolves every usable SSE descriptor, ignoring unknown types and
// URLs that are neither HTTPS nor loopback HTTP.
func streamURLs(descriptors []eventStreamDescriptor, base string) []string {
	var urls []string
	for _, descriptor := range descriptors {
		if descriptor.Type != "sse" {
			continue
		}
		raw := descriptor.URL
		resolvedBase := base
		if raw == "" && descriptor.Endpoint != nil {
			raw = descriptor.Endpoint.RequestURI
			if descriptor.Endpoint.Origin != "" {
				resolvedBase = descriptor.Endpoint.Origin
			}
		}
		reference, err := url.Parse(raw)
		if err != nil || raw == "" {
			continue
		}
		origin, err := url.Parse(resolvedBase)
		if err != nil {
			continue
		}
		target := origin.ResolveReference(reference)
		if target.User != nil || target.Fragment != "" || target.Hostname() == "" ||
			(target.Scheme != "https" && !(target.Scheme == "http" && (target.Hostname() == "localhost" || target.Hostname() == "127.0.0.1"))) {
			continue
		}
		if address := target.String(); !slices.Contains(urls, address) {
			urls = append(urls, address)
		}
	}
	return urls
}

// streamInactivityDelay returns the first advertised inactivityDelaySec.
func streamInactivityDelay(descriptors []eventStreamDescriptor) time.Duration {
	for _, descriptor := range descriptors {
		if descriptor.InactivityDelaySec >= 1 {
			return time.Duration(descriptor.InactivityDelaySec) * time.Second
		}
	}
	return 0
}

// lastModified validates an event's lastModified as Unix seconds or an RFC 3339
// date-time, returning its query-parameter form or "" when invalid.
func (h configurationHint) lastModified() string {
	if len(h.LastModified) == 0 {
		return ""
	}
	var seconds int64
	if err := json.Unmarshal(h.LastModified, &seconds); err == nil {
		if seconds < 0 {
			return ""
		}
		return strconv.FormatInt(seconds, 10)
	}
	var date string
	if err := json.Unmarshal(h.LastModified, &date); err != nil || len(date) > 256 {
		return ""
	}
	if _, err := time.Parse(time.RFC3339Nano, date); err != nil {
		return ""
	}
	return date
}

func (c *FlagshipClient) bulkEndpoint() (string, error) {
	u, err := url.Parse(c.endpoint)
	if err != nil || !strings.HasSuffix(u.Path, "/evaluate") {
		return "", errors.New("configuration events require an endpoint ending in /evaluate")
	}
	u.Path = strings.TrimSuffix(u.Path, "/evaluate") + "/ofrep/v1/evaluate/flags"
	u.RawQuery = ""
	u.Fragment = ""
	return u.String(), nil
}

// bulkVersion identifies the configuration a bulk evaluation response reflects.
// version is empty for a server that does not send metadata.version.
type bulkVersion struct {
	version string
	etag    string
	streams []eventStreamDescriptor
}

// identity is what tells two configurations apart: the version, else the ETag.
func (v bulkVersion) identity() string {
	if v.version != "" {
		return v.version
	}
	return v.etag
}

func (c *FlagshipClient) fetchBulkVersion(ctx context.Context, hint string, discover bool) (bulkVersion, error) {
	endpoint, err := c.bulkEndpoint()
	if err != nil {
		return bulkVersion{}, err
	}
	u, _ := url.Parse(endpoint)
	if hint != "" {
		query := u.Query()
		query.Set("flagConfigEtag", hint)
		u.RawQuery = query.Encode()
	}
	request := evaluationRequest{method: http.MethodPost, url: u.String(), body: []byte(`{"context":{}}`)}
	if discover {
		request.extraHeaders = http.Header{"Flagship-Event-Stream": []string{"sse"}}
	}
	parse := func(resp *http.Response) (bulkVersion, error) {
		if resp.StatusCode == http.StatusUnauthorized || resp.StatusCode == http.StatusForbidden || resp.StatusCode == http.StatusNotFound {
			return bulkVersion{}, newError(ErrorCodeBadRequest, fmt.Sprintf("configuration discovery returned HTTP %d", resp.StatusCode), resp.StatusCode, nil)
		}
		if resp.StatusCode != http.StatusOK {
			return bulkVersion{}, newError(ErrorCodeNetwork, fmt.Sprintf("configuration discovery returned HTTP %d", resp.StatusCode), resp.StatusCode, nil)
		}
		body, err := readBody(resp, io.LimitReader(resp.Body, 16<<20))
		if err != nil {
			return bulkVersion{}, err
		}
		var result struct {
			Metadata struct {
				Version string `json:"version"`
			} `json:"metadata"`
			EventStreams []eventStreamDescriptor `json:"eventStreams"`
		}
		if err := json.Unmarshal(body, &result); err != nil {
			return bulkVersion{}, newError(ErrorCodeParse, "invalid configuration discovery response", resp.StatusCode, err)
		}
		return bulkVersion{version: result.Metadata.Version, etag: resp.Header.Get("ETag"), streams: result.EventStreams}, nil
	}
	return fetchWithRetry(ctx, c, request, "", parse)
}

// hintSettled reports whether a full response answers a change event: it
// carries the announced version, as metadata.version or as its ETag, or it has
// no version to compare. Any other version may predate the change.
func hintSettled(hint, version, etag string) bool {
	return hint == "" || version == "" || version == hint || (etag != "" && opaqueTag(etag) == opaqueTag(hint))
}

// opaqueTag strips the weak prefix and the quotes from an entity tag.
func opaqueTag(etag string) string {
	return strings.Trim(strings.TrimPrefix(strings.TrimSpace(etag), "W/"), `"`)
}

func (c *FlagshipClient) openStream(ctx context.Context, address string) (*http.Response, context.CancelFunc, error) {
	streamCtx, cancel := context.WithCancel(ctx)
	req, err := http.NewRequestWithContext(streamCtx, http.MethodGet, address, nil)
	if err != nil {
		cancel()
		return nil, nil, errors.New("invalid configuration stream URL")
	}
	req.Header.Set("Accept", "text/event-stream")
	client := *c.httpClient
	client.Timeout = 0
	client.CheckRedirect = func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }
	timeout := c.timeout
	if timeout <= 0 {
		timeout = defaultTimeout
	}
	timer := time.AfterFunc(timeout, cancel)
	resp, err := client.Do(req)
	timer.Stop()
	if err != nil {
		cancel()
		return nil, nil, errors.New("configuration stream connection failed")
	}
	if resp.StatusCode != http.StatusOK || !strings.HasPrefix(strings.ToLower(resp.Header.Get("Content-Type")), "text/event-stream") {
		resp.Body.Close()
		cancel()
		return nil, nil, &streamStatusError{status: resp.StatusCode}
	}
	return resp, cancel, nil
}

// streamStatusError is a stream connection refused with an HTTP status. A 401
// or 403 is no different from other statuses: it concerns the short-lived
// credential in the stream URL, not the provider's credentials.
type streamStatusError struct{ status int }

func (e *streamStatusError) Error() string {
	return fmt.Sprintf("configuration stream returned HTTP %d", e.status)
}

func readConfigurationEvents(body io.Reader, onHint func(configurationHint) error) error {
	scanner := bufio.NewScanner(body)
	scanner.Buffer(make([]byte, 4<<10), 64<<10)
	var data bytes.Buffer
	eventType := ""
	dispatch := func() error {
		if data.Len() == 0 || (eventType != "" && eventType != "message") {
			data.Reset()
			eventType = ""
			return nil
		}
		var hint configurationHint
		err := json.Unmarshal(data.Bytes(), &hint)
		data.Reset()
		eventType = ""
		if err != nil || hint.Type != "refetchEvaluation" || len(hint.ETag) > 256 {
			return nil
		}
		return onHint(hint)
	}
	for scanner.Scan() {
		line := strings.TrimSuffix(scanner.Text(), "\r")
		if line == "" {
			if err := dispatch(); err != nil {
				return err
			}
		} else if strings.HasPrefix(line, "data:") {
			if data.Len()+len(line) > 64<<10 {
				return errors.New("configuration event too large")
			}
			if data.Len() > 0 {
				data.WriteByte('\n')
			}
			data.WriteString(strings.TrimPrefix(strings.TrimPrefix(line, "data:"), " "))
		} else if strings.HasPrefix(line, "event:") {
			eventType = strings.TrimSpace(strings.TrimPrefix(line, "event:"))
		}
	}
	if err := scanner.Err(); err != nil {
		return errors.New("configuration stream read failed")
	}
	return io.EOF
}

func (p *ServerProvider) configurationEventsLoop(ctx context.Context, epoch uint64) {
	defer p.refreshWG.Done()
	delay := streamReconnectBaseDelay
	connectedBefore := false
	// pending is a hinted version whose refetch failed. It survives reconnects so
	// the change is applied without waiting for another event.
	var pending *string
	// interrupted is set once the current outage has been reported. Definitions
	// polls can make a local-evaluation provider READY during an outage, and
	// further failed reconnects must not take that back.
	interrupted := false
	for ctx.Err() == nil && p.epoch.Load() == epoch {
		discovery := p.client.definitionsEndpoint
		var descriptors []eventStreamDescriptor
		var discovered bulkVersion
		var err error
		if p.localEvaluation {
			var result definitionsFetchResult
			result, err = p.client.fetchDefinitionsHint(ctx, "", "", true)
			descriptors = result.EventStreams
		} else {
			discovered, err = p.client.fetchBulkVersion(ctx, "", true)
			descriptors = discovered.streams
			discovery, _ = p.client.bulkEndpoint()
		}
		var address string
		if err == nil {
			address, err = streamURL(descriptors, discovery)
		}
		if err == nil {
			var response *http.Response
			var cancel context.CancelFunc
			response, cancel, err = p.client.openStream(ctx, address)
			if err == nil {
				opened := time.Now()
				if !p.localEvaluation && !connectedBefore {
					p.snapshotMu.Lock()
					p.remoteVersion = discovered.identity()
					p.snapshotMu.Unlock()
				}
				catchUp := ""
				if pending != nil {
					catchUp = *pending
				}
				if refreshErr := p.refreshFromHint(ctx, epoch, catchUp, connectedBefore); refreshErr == nil {
					p.setPending(&pending, nil)
					connectedBefore = true
					interrupted = false
					p.setStreamStatus(true)
					var delivered bool
					delivered, err = p.consumeHints(ctx, epoch, response, &pending)
					p.setStreamStatus(false)
					if delivered || time.Since(opened) >= streamStableDuration {
						// A stream that closes as soon as it opens keeps backing off.
						delay = streamReconnectBaseDelay
					}
				} else {
					if !isTransientRefreshError(refreshErr) {
						p.setPending(&pending, nil)
					}
					err = errors.New("configuration refresh failed")
				}
				response.Body.Close()
				cancel()
			}
		}
		if isGoneError(err) && p.cache != nil {
			p.cache.clear()
		}
		if ctx.Err() != nil || p.epoch.Load() != epoch {
			return
		}
		if !interrupted && (p.localEvaluation || p.cache != nil) && p.stale.CompareAndSwap(false, true) {
			p.emit(openfeature.ProviderStale, openfeature.ProviderEventDetails{Message: "Configuration stream interrupted"})
		}
		interrupted = true
		if p.logging {
			p.logger.WarnContext(ctx, "Flagship configuration stream interrupted")
		}
		wait := delay + time.Duration(rand.Int63n(int64(delay)/2+1))
		if sleepWithContext(ctx, wait) != nil {
			return
		}
		delay = min(maxStreamReconnectDelay, delay*2)
	}
}

// setPending records the change event that still needs a refetch, or nil.
// hintPending keeps definitions polls from reporting older data as fresh.
func (p *ServerProvider) setPending(pending **string, etag *string) {
	*pending = etag
	p.hintPending.Store(etag != nil)
}

// consumeHints reads change events from an open stream and refetches for each.
// A refetch that fails transiently, such as a 503 for a version the server
// cannot confirm yet, stays pending and is retried with backoff until it
// succeeds or a later event supersedes it. *pending still holds the hint when
// the stream ends first, so the reconnect refetch can carry it. delivered
// reports whether the stream carried any event.
func (p *ServerProvider) consumeHints(ctx context.Context, epoch uint64, response *http.Response, pending **string) (delivered bool, err error) {
	readCtx, stop := context.WithCancel(ctx)
	hints := make(chan configurationHint, 16)
	done := make(chan error, 1)
	go func() {
		done <- readConfigurationEvents(response.Body, func(hint configurationHint) error {
			select {
			case hints <- hint:
				return nil
			case <-readCtx.Done():
				return readCtx.Err()
			}
		})
	}()
	finished := false
	defer func() {
		stop()
		response.Body.Close()
		if !finished {
			<-done
		}
	}()
	retry := time.NewTimer(time.Hour)
	retry.Stop()
	defer retry.Stop()
	attempt := 0
	for {
		select {
		case err := <-done:
			finished = true
			// An event read just before the stream ended is still owed a refetch.
			for {
				select {
				case hint := <-hints:
					delivered = true
					etag := hint.ETag
					p.setPending(pending, &etag)
					continue
				default:
				}
				return delivered, err
			}
		case hint := <-hints:
			delivered = true
			etag := hint.ETag
			p.setPending(pending, &etag)
			attempt = 0
		case <-retry.C:
		}
		if *pending == nil {
			continue
		}
		err := p.refreshFromHintOnce(ctx, epoch, **pending, true)
		if err == nil {
			p.setPending(pending, nil)
			retry.Stop()
			continue
		}
		if ctx.Err() != nil || p.epoch.Load() != epoch {
			return delivered, err
		}
		transient := isTransientRefreshError(err)
		if !transient && (isGoneError(err) || attempt >= len(hintRetryDelays)-1) {
			// Rejected credentials, a removed app, or a version that never
			// matched: drop the hint and let the reconnect path resynchronize.
			p.setPending(pending, nil)
			return delivered, errors.New("configuration refresh failed")
		}
		if (p.localEvaluation || p.cache != nil) && p.stale.CompareAndSwap(false, true) {
			p.emit(openfeature.ProviderStale, openfeature.ProviderEventDetails{Message: err.Error()})
		}
		retry.Reset(hintRetryDelays[min(attempt, len(hintRetryDelays)-1)])
		attempt++
	}
}

// refreshFromHint refetches until it succeeds, for a limited number of attempts.
func (p *ServerProvider) refreshFromHint(ctx context.Context, epoch uint64, hint string, notification bool) error {
	err := errors.New("configuration refresh cancelled")
	for attempt := 0; attempt < len(hintRetryDelays) && ctx.Err() == nil && p.epoch.Load() == epoch; attempt++ {
		if attempt > 0 && sleepWithContext(ctx, hintRetryDelays[attempt-1]) != nil {
			break
		}
		if err = p.refreshFromHintOnce(ctx, epoch, hint, notification); err == nil || isGoneError(err) {
			break
		}
	}
	return err
}

func (p *ServerProvider) refreshFromHintOnce(ctx context.Context, epoch uint64, hint string, notification bool) error {
	var err error
	if p.localEvaluation {
		err = p.refreshSnapshot(ctx, false, epoch, hint, true, notification)
	} else {
		var current bulkVersion
		current, err = p.client.fetchBulkVersion(ctx, hint, false)
		if err == nil && !hintSettled(hint, current.version, current.etag) {
			err = errVersionNotPropagated
			p.applyUnannouncedVersion(epoch, current.identity(), notification)
		}
		if err == nil && p.epoch.Load() == epoch {
			p.snapshotMu.Lock()
			if p.epoch.Load() == epoch {
				if p.cache != nil {
					p.cache.clear()
				}
				// Without a version or an ETag a change cannot be ruled out.
				if version := current.identity(); notification && (version == "" || version != p.remoteVersion) {
					p.emit(openfeature.ProviderConfigChange, openfeature.ProviderEventDetails{})
				}
				p.remoteVersion = current.identity()
				if p.stale.CompareAndSwap(true, false) {
					p.emit(openfeature.ProviderReady, openfeature.ProviderEventDetails{})
				}
			}
			p.snapshotMu.Unlock()
		}
		if isGoneError(err) && p.cache != nil {
			p.cache.clear()
		}
	}
	return err
}

// applyUnannouncedVersion drops cached evaluations when a refetch for a change
// event finds neither the announced version nor the one they came from. The
// event stays pending, so the provider is not reported as recovered.
func (p *ServerProvider) applyUnannouncedVersion(epoch uint64, version string, notification bool) {
	p.snapshotMu.Lock()
	defer p.snapshotMu.Unlock()
	if p.epoch.Load() != epoch || version == p.remoteVersion {
		return
	}
	if p.cache != nil {
		p.cache.clear()
	}
	p.remoteVersion = version
	if notification {
		p.emit(openfeature.ProviderConfigChange, openfeature.ProviderEventDetails{})
	}
}

// errVersionNotPropagated reports a successful refetch that returned a version
// other than the hinted one.
var errVersionNotPropagated = errors.New("configuration version has not propagated")

// isGoneError reports rejected credentials or a missing app.
func isGoneError(err error) bool {
	flagshipErr, ok := asFlagshipError(err)
	return ok && (flagshipErr.StatusCode == http.StatusUnauthorized || flagshipErr.StatusCode == http.StatusForbidden || flagshipErr.StatusCode == http.StatusNotFound)
}

// isTransientRefreshError reports a failure worth retrying for as long as the
// hint is pending: a 5xx (including the 503 a server returns while it cannot
// confirm the hinted version), a 429, a timeout, or a network error.
func isTransientRefreshError(err error) bool {
	if err == nil || errors.Is(err, errVersionNotPropagated) {
		return false
	}
	var limited *rateLimitError
	if errors.As(err, &limited) {
		return true
	}
	flagshipErr, ok := asFlagshipError(err)
	if !ok {
		return false
	}
	if flagshipErr.StatusCode == 0 {
		return flagshipErr.Code == ErrorCodeNetwork || flagshipErr.Code == ErrorCodeTimeout
	}
	return flagshipErr.StatusCode >= 500 || flagshipErr.StatusCode == http.StatusTooManyRequests
}
