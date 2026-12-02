package core

import (
	"agent/dev"
	"context"
	"fmt"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

// hasUnconfiguredRemoteMCPPlaceholder checks whether a remote MCP entry still
// carries a template placeholder (such as REPLACE_WITH_YOUR_MIND_TOKEN) so
// sessions start cleanly before optional remote credentials are filled in.
func hasUnconfiguredRemoteMCPPlaceholder(cfg RemoteMCPConfig) bool {
	if strings.Contains(cfg.URL, "REPLACE_WITH_") {
		return true
	}
	for _, value := range cfg.Headers {
		if strings.Contains(value, "REPLACE_WITH_") {
			return true
		}
	}
	return false
}

func resolveRemoteMCPConfig(workspace *Workspace, cfg RemoteMCPConfig) RemoteMCPConfig {
	resolved := cfg
	resolved.URL = workspace.Encode(cfg.URL)
	if len(cfg.Headers) > 0 {
		resolved.Headers = make(map[string]string, len(cfg.Headers))
		for k, v := range cfg.Headers {
			resolved.Headers[k] = workspace.Encode(v)
		}
	}
	return resolved
}

func remoteMCPSecrets(remote map[string]RemoteMCPConfig) []string {
	var secrets []string
	for _, cfg := range remote {
		if hasUnconfiguredRemoteMCPPlaceholder(cfg) {
			continue
		}
		for _, v := range cfg.Headers {
			trimmed := strings.TrimSpace(v)
			if len(trimmed) >= 8 && !strings.Contains(trimmed, "${") {
				secrets = append(secrets, trimmed)
			}
			for _, prefix := range []string{"Bearer ", "bearer "} {
				if strings.HasPrefix(trimmed, prefix) {
					token := strings.TrimSpace(strings.TrimPrefix(trimmed, prefix))
					if len(token) >= 8 && !strings.Contains(token, "${") {
						secrets = append(secrets, token)
					}
				}
			}
		}
	}
	return secrets
}

// HasUnconfiguredRemoteMCPPlaceholder reports whether cfg still contains a
// template placeholder (such as REPLACE_WITH_YOUR_MIND_TOKEN).
func HasUnconfiguredRemoteMCPPlaceholder(cfg RemoteMCPConfig) bool {
	return hasUnconfiguredRemoteMCPPlaceholder(cfg)
}

// ProbeRemoteMCP connects to a remote MCP endpoint, verifies tool listing, and
// closes the connection immediately. Used by the setup wizard test button.
func ProbeRemoteMCP(name string, cfg RemoteMCPConfig) (int, error) {
	tool, err := newRemoteMCPTool(name, cfg)
	if err != nil {
		return 0, err
	}
	defer tool.Close()
	funcs, err := tool.Functions()
	if err != nil {
		return 0, err
	}
	return len(funcs), nil
}

// RemoteMCPTool reuses the local tool's discovery, execution and result handling.
type RemoteMCPTool struct {
	LocalMCPTool
	cancel context.CancelFunc
}

var _ Tool = (*RemoteMCPTool)(nil)

// newRemoteMCPTool connects and initializes a remote MCP server. Register the
// returned tool with tm.AddTool(tool.NameSpace(), tool), then Close it when done.
// Streamable HTTP uses request/response streams, not a standalone notification
// stream, so an optional long-lived GET cannot block initialization.
func newRemoteMCPTool(name string, config RemoteMCPConfig) (*RemoteMCPTool, error) {
	dev.Log("connecting to remote MCP:", config.URL)
	defer dev.Log("finished connecting to remote MCP:", config.URL)

	endpoint, err := url.Parse(config.URL)
	if err != nil {
		return nil, fmt.Errorf("invalid remote MCP URL: %w", err)
	}
	if (endpoint.Scheme != "http" && endpoint.Scheme != "https") || endpoint.Hostname() == "" || endpoint.Fragment != "" {
		return nil, fmt.Errorf("remote MCP URL must be an absolute HTTP(S) URL without a fragment")
	}
	if config.ConnectTimeout < 0 {
		return nil, fmt.Errorf("remote MCP connect timeout must not be negative")
	}
	timeout := config.ConnectTimeout
	if timeout == 0 {
		timeout = 5 * time.Minute
	}

	httpClient := &http.Client{}
	if len(config.Headers) > 0 {
		headers := make(http.Header, len(config.Headers))
		for key, value := range config.Headers {
			headers.Set(key, value)
		}
		httpClient.Transport = &remoteMCPHeaderTransport{base: http.DefaultTransport, headers: headers, endpoint: endpoint}
	}

	var transport mcp.Transport
	switch config.Transport {
	case "", "streamable-http":
		transport = &mcp.StreamableClientTransport{
			Endpoint:             config.URL,
			HTTPClient:           httpClient,
			DisableStandaloneSSE: true,
		}
	case "sse":
		transport = &mcp.SSEClientTransport{Endpoint: config.URL, HTTPClient: httpClient}
	default:
		return nil, fmt.Errorf("unsupported remote MCP transport %q", config.Transport)
	}

	// SSE keeps the connection context for its lifetime. Only cancel it on
	// initialization timeout, failure or Close, not on successful return.
	ctx, cancel := context.WithCancel(context.Background())
	timer := time.AfterFunc(timeout, cancel)
	client := mcp.NewClient(&mcp.Implementation{Name: "agent", Version: "v0.0.1"}, nil)
	server, err := client.Connect(ctx, transport, nil)
	stopped := timer.Stop()
	if err != nil || !stopped {
		cancel()
		if server != nil {
			server.Close()
		}
		if !stopped {
			return nil, fmt.Errorf("connect remote MCP %q: %w", name, context.DeadlineExceeded)
		}
		return nil, fmt.Errorf("connect remote MCP %q: %w", name, err)
	}
	return &RemoteMCPTool{
		LocalMCPTool: LocalMCPTool{name: name, server: server},
		cancel:       cancel,
	}, nil
}

func (m *RemoteMCPTool) Close() {
	if m.cancel != nil {
		defer m.cancel()
	}
	m.LocalMCPTool.Close()
}

type remoteMCPHeaderTransport struct {
	base     http.RoundTripper
	headers  http.Header
	endpoint *url.URL
}

func (t *remoteMCPHeaderTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	cloned := req.Clone(req.Context())
	// Do not inject credentials into cross-origin redirects or SSE endpoints.
	if req.URL.Scheme == t.endpoint.Scheme && req.URL.Host == t.endpoint.Host {
		for key, values := range t.headers {
			cloned.Header[key] = append([]string(nil), values...)
		}
	}
	return t.base.RoundTrip(cloned)
}
