package core

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func TestRemoteMCPToolInitializationWithoutStandaloneSSE(t *testing.T) {
	server := mcp.NewServer(&mcp.Implementation{Name: "legacy", Version: "1"}, nil)
	handler := mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return server }, nil)
	var sseRequests atomic.Int32
	httpServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet {
			sseRequests.Add(1)
			select {
			case <-r.Context().Done():
			case <-time.After(time.Second):
			}
			w.WriteHeader(http.StatusMethodNotAllowed)
			return
		}
		if r.Method == http.MethodPost {
			body, err := io.ReadAll(r.Body)
			if err != nil {
				t.Error(err)
				http.Error(w, "read request", http.StatusBadRequest)
				return
			}
			var request struct {
				Method string `json:"method"`
			}
			if err := json.Unmarshal(body, &request); err != nil {
				t.Error(err)
				http.Error(w, "invalid request", http.StatusBadRequest)
				return
			}
			if request.Method == "server/discover" {
				w.Header().Set("Content-Type", "application/json")
				w.WriteHeader(http.StatusBadRequest)
				_, err := io.WriteString(w, `{"jsonrpc":"2.0","error":{"code":-32000,"message":"Bad Request: No valid session ID provided"},"id":null}`)
				if err != nil {
					t.Error(err)
				}
				return
			}
			r.Body = io.NopCloser(bytes.NewReader(body))
		}
		handler.ServeHTTP(w, r)
	}))
	defer httpServer.Close()

	tool, err := newRemoteMCPTool("legacy", RemoteMCPConfig{
		URL: httpServer.URL, ConnectTimeout: 500 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer tool.Close()
	if n := sseRequests.Load(); n != 0 {
		t.Fatalf("opened %d standalone SSE streams during initialization", n)
	}
	if _, err := tool.Functions(); err != nil {
		t.Fatal(err)
	}
}

func TestRemoteMCPTool(t *testing.T) {
	for _, transport := range []string{"", "streamable-http", "sse"} {
		t.Run("transport="+transport, func(t *testing.T) {
			server := mcp.NewServer(&mcp.Implementation{Name: "remote-test", Version: "1"}, &mcp.ServerOptions{PageSize: 1})
			server.AddTool(&mcp.Tool{
				Name: "echo", Description: "Echo input",
				InputSchema: map[string]any{"type": "object"},
			}, func(ctx context.Context, req *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
				var args struct {
					Text string `json:"text"`
				}
				if err := json.Unmarshal(req.Params.Arguments, &args); err != nil {
					return nil, err
				}
				return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: args.Text}}}, nil
			})
			server.AddTool(&mcp.Tool{
				Name: "structured", InputSchema: map[string]any{"type": "object"},
			}, func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
				return &mcp.CallToolResult{StructuredContent: map[string]any{"ok": true}}, nil
			})
			server.AddTool(&mcp.Tool{
				Name: "failure", InputSchema: map[string]any{"type": "object"},
			}, func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
				return &mcp.CallToolResult{IsError: true, Content: []mcp.Content{&mcp.TextContent{Text: "failed"}}}, nil
			})
			server.AddTool(&mcp.Tool{
				Name: "wait", InputSchema: map[string]any{"type": "object"},
			}, func(ctx context.Context, _ *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
				<-ctx.Done()
				return nil, ctx.Err()
			})
			var handler http.Handler
			if transport == "sse" {
				handler = mcp.NewSSEHandler(func(*http.Request) *mcp.Server { return server }, nil)
			} else {
				streamable := mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return server }, nil)
				handler = streamable
			}
			var unauthorized atomic.Int32
			httpServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Header.Get("Authorization") != "Bearer test-token" || r.Header.Get("X-Test") != "test" {
					unauthorized.Add(1)
					http.Error(w, "unauthorized", http.StatusUnauthorized)
					return
				}
				handler.ServeHTTP(w, r)
			}))
			defer httpServer.Close()

			tool, err := newRemoteMCPTool("remote", RemoteMCPConfig{
				URL: httpServer.URL, Transport: transport,
				Headers:        map[string]string{"Authorization": "Bearer test-token", "X-Test": "test"},
				ConnectTimeout: time.Second,
			})
			if err != nil {
				t.Fatal(err)
			}
			defer tool.Close()
			tm := &ToolManager{tools: make(map[string]Tool)}
			tm.AddTool(tool.NameSpace(), tool)
			functions, err := tool.Functions()
			if err != nil || len(functions) != 4 {
				t.Fatalf("Functions() = %v, %v; want four paginated tools", functions, err)
			}
			result, err := tm.Call("remote_echo", "call-1", `{"text":"hello"}`, time.Second)
			if err != nil || result != "hello" {
				t.Fatalf("echo = %q, %v", result, err)
			}
			result, err = tool.Execute("structured", "", "", time.Second)
			if err != nil || result != `{"ok":true}` {
				t.Fatalf("structured = %q, %v", result, err)
			}
			result, err = tool.Execute("failure", "", "", time.Second)
			if err == nil || result != "failed" {
				t.Fatalf("failure = %q, %v", result, err)
			}
			if _, err := tool.Execute("echo", "", "{", time.Second); err == nil {
				t.Fatal("invalid JSON succeeded")
			}
			if _, err := tool.Execute("wait", "", "", 20*time.Millisecond); !errors.Is(err, context.DeadlineExceeded) {
				t.Fatalf("wait error = %v; want deadline exceeded", err)
			}
			// A successful handshake must stop its timeout without killing SSE.
			time.Sleep(1100 * time.Millisecond)
			if _, err := tool.Functions(); err != nil {
				t.Fatalf("session did not survive connect timeout: %v", err)
			}
			tool.Close()
			if _, err := tool.Functions(); err == nil {
				t.Fatal("closed connection still usable")
			}
			if n := unauthorized.Load(); n != 0 {
				t.Fatalf("%d requests missing configured headers", n)
			}
		})
	}
}

func TestRemoteMCPToolInvalidConfig(t *testing.T) {
	for _, config := range []RemoteMCPConfig{
		{}, {URL: "file:///tmp/mcp"}, {URL: "/mcp"}, {URL: "https://"},
		{URL: "http://[invalid"}, {URL: "https://example.com/mcp#fragment"},
		{URL: "https://example.com", Transport: "unknown"},
		{URL: "https://example.com", ConnectTimeout: -time.Second},
	} {
		if tool, err := newRemoteMCPTool("remote", config); err == nil || tool != nil {
			t.Fatalf("config %+v returned %v, %v", config, tool, err)
		}
	}
}

func TestRemoteMCPToolConnectionErrors(t *testing.T) {
	for _, transport := range []string{"streamable-http", "sse"} {
		t.Run(transport, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				http.Error(w, "unauthorized", http.StatusUnauthorized)
			}))
			defer server.Close()
			if _, err := newRemoteMCPTool("remote", RemoteMCPConfig{
				URL: server.URL, Transport: transport, ConnectTimeout: time.Second,
			}); err == nil || !strings.Contains(err.Error(), "connect remote MCP") {
				t.Fatalf("authentication error = %v", err)
			}
		})
	}
	release := make(chan struct{})
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		select {
		case <-r.Context().Done():
		case <-release:
		}
	}))
	defer server.Close()
	defer close(release)
	if _, err := newRemoteMCPTool("remote", RemoteMCPConfig{
		URL: server.URL, ConnectTimeout: 20 * time.Millisecond,
	}); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("connection timeout = %v", err)
	}
}

func TestRemoteMCPHeaders(t *testing.T) {
	var leaked atomic.Bool
	target := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		leaked.Store(r.Header.Get("X-Api-Key") != "")
	}))
	defer target.Close()
	source := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, target.URL, http.StatusTemporaryRedirect)
	}))
	defer source.Close()
	// Exercise the transport used by the constructor, including HTTP redirects.
	endpoint, err := http.NewRequest(http.MethodGet, source.URL, nil)
	if err != nil {
		t.Fatal(err)
	}
	client := &http.Client{Transport: &remoteMCPHeaderTransport{
		base: http.DefaultTransport, headers: http.Header{"X-Api-Key": {"secret"}}, endpoint: endpoint.URL,
	}}
	resp, err := client.Do(endpoint)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if leaked.Load() {
		t.Fatal("configured credentials leaked to a different origin")
	}
	if endpoint.Header.Get("X-Api-Key") != "" {
		t.Fatal("transport mutated caller request")
	}
}
