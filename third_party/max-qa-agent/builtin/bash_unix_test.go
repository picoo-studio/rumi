//go:build unix

package builtin

import (
	"agent/core"
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func testBashTool(t *testing.T) *BashTool {
	t.Helper()
	var tool *BashTool
	session := core.NewSession(t.TempDir(), core.Config{Skills: t.TempDir()}, func(tm *core.ToolManager, pm *core.PluginManager) {
		tool = NewBashTool(tm)
	}, nil)
	t.Cleanup(session.Close)
	return tool
}

func TestBashTimeoutKillsPipelineDescendants(t *testing.T) {
	tool := testBashTool(t)
	start := time.Now()
	_, err := tool.ExecuteContext(context.Background(), "run", "", `{"command":"(sleep 1; touch orphan-marker) | cat"}`, 150*time.Millisecond)
	if !errors.Is(err, context.DeadlineExceeded) || time.Since(start) > 2*time.Second {
		t.Fatalf("timeout did not return promptly: %v", err)
	}
	time.Sleep(1100 * time.Millisecond)
	if _, err := os.Stat(filepath.Join(tool.toolManager.Workspace().SessionUserDir(), "orphan-marker")); !os.IsNotExist(err) {
		t.Fatalf("child survived timeout: %v", err)
	}
}

func TestBashExplicitTimeoutAndExitErrors(t *testing.T) {
	tool := testBashTool(t)
	result, err := tool.Execute("run", "", `{"command":"sleep 0.1; printf completed","timeout_seconds":2}`, 10*time.Millisecond)
	if err != nil || result != "completed" {
		t.Fatalf("explicit deadline ignored: %q %v", result, err)
	}
	result, err = tool.Execute("run", "", `{"command":"printf install-error; exit 7"}`, time.Second)
	if err == nil || !strings.Contains(result, "install-error") {
		t.Fatalf("nonzero exit concealed: %q %v", result, err)
	}
	_, err = tool.Execute("run", "", `{"command":"true","timeout_seconds":601}`, time.Second)
	if err == nil {
		t.Fatal("unbounded timeout accepted")
	}
}
