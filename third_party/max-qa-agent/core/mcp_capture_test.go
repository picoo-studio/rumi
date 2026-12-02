package core

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func TestSnapshotCaptureRecoveryIsBoundedAndNeverReplaysActions(t *testing.T) {
	for _, sample := range []struct {
		name, toolName, action, code string
		failures, wantCalls          int32
		timeout                      time.Duration
		wantSuccess                  bool
	}{
		{"transient", "android-mcp", "observe_ui", "UNSTABLE_SNAPSHOT", 2, 3, 10 * time.Second, true},
		{"persistent", "android-mcp", "observe_ui", "UNSTABLE_SNAPSHOT", 9, 3, 10 * time.Second, false},
		{"cancel-backoff", "android-mcp", "observe_ui", "UNSTABLE_SNAPSHOT", 9, 1, 150 * time.Millisecond, false},
		{"never-click", "android-mcp", "act_node", "UNSTABLE_SNAPSHOT", 9, 1, time.Second, false},
		{"other-error", "android-mcp", "observe_ui", "HELPER_UNAVAILABLE", 9, 1, time.Second, false},
		{"other-server", "other-mcp", "observe_ui", "UNSTABLE_SNAPSHOT", 9, 1, time.Second, false},
	} {
		t.Run(sample.name, func(t *testing.T) {
			server := mcp.NewServer(&mcp.Implementation{Name: "capture-test", Version: "1"}, nil)
			var calls atomic.Int32
			server.AddTool(&mcp.Tool{Name: sample.action, InputSchema: map[string]any{"type": "object"}},
				func(context.Context, *mcp.CallToolRequest) (*mcp.CallToolResult, error) {
					if calls.Add(1) <= sample.failures {
						return &mcp.CallToolResult{IsError: true, StructuredContent: map[string]any{
							"error": map[string]any{"code": sample.code, "message": "capture did not converge"},
						}}, nil
					}
					return &mcp.CallToolResult{Content: []mcp.Content{&mcp.TextContent{Text: "snapshot_id: fresh"}}}, nil
				})
			httpServer := httptest.NewServer(mcp.NewStreamableHTTPHandler(func(*http.Request) *mcp.Server { return server }, nil))
			defer httpServer.Close()
			client := mcp.NewClient(&mcp.Implementation{Name: "test", Version: "1"}, nil)
			connection, err := client.Connect(context.Background(), &mcp.StreamableClientTransport{Endpoint: httpServer.URL}, nil)
			if err != nil {
				t.Fatal(err)
			}
			tool := &LocalMCPTool{name: sample.toolName, server: connection}
			defer tool.Close()
			start := time.Now()
			result, err := tool.ExecuteContext(context.Background(), sample.action, "", `{}`, sample.timeout)
			if (err == nil) != sample.wantSuccess || calls.Load() != sample.wantCalls {
				t.Fatalf("unexpected recovery: calls=%d result=%q err=%v", calls.Load(), result, err)
			}
			if sample.wantSuccess && (!strings.Contains(result, "此前 2 次") || !strings.Contains(result, "snapshot_id: fresh")) {
				t.Fatalf("failure evidence or final snapshot omitted: %s", result)
			}
			if sample.name == "persistent" {
				var failed *MCPToolError
				if !errors.As(err, &failed) || failed.Code != "UNSTABLE_SNAPSHOT" {
					t.Fatalf("actual persistent failure hidden: %v", err)
				}
			}
			if sample.name == "cancel-backoff" && (!errors.Is(err, context.DeadlineExceeded) || time.Since(start) > 2*time.Second) {
				t.Fatalf("cancellation did not interrupt recovery: %v", err)
			}
		})
	}
}
