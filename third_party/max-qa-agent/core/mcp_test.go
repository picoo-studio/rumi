package core

import (
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestLocalMCPPreservesConfiguredArgumentPlaceholders(t *testing.T) {
	args := []string{SESSION_DIR, SESSION_USER_DIR + "/browser-artifacts"}
	want := append([]string(nil), args...)
	tm := newToolManager(newWorkspace(t.TempDir()))
	_, err := newMCPTool(tm, "probe", "/usr/bin/false", args...)
	if err == nil {
		t.Fatal("expected connection failure from false")
	}
	if !reflect.DeepEqual(args, want) {
		t.Fatalf("configured arguments were modified: got %q, want %q", args, want)
	}
}

func TestResolveMCPCommandAcrossPlatforms(t *testing.T) {
	dir := t.TempDir()
	files := []string{
		"android-mcp",
		"android-mcp.cmd",
		"android-mcp-darwin-arm64",
		"android-mcp-darwin-amd64",
		"android-mcp-linux-arm64",
		"android-mcp-linux-amd64",
		"android-mcp-windows-arm64.exe",
		"android-mcp-windows-amd64.exe",
		"single-mcp",
		"winonly.cmd",
	}
	for _, name := range files {
		if err := os.WriteFile(filepath.Join(dir, name), []byte("stub"), 0755); err != nil {
			t.Fatal(err)
		}
	}

	generic := filepath.Join(dir, "android-mcp")
	for _, tc := range []struct {
		name   string
		cmd    string
		goos   string
		goarch string
		want   string
	}{
		{"darwin-arm64", generic, "darwin", "arm64", filepath.Join(dir, "android-mcp-darwin-arm64")},
		{"darwin-amd64", generic, "darwin", "amd64", filepath.Join(dir, "android-mcp-darwin-amd64")},
		{"linux-arm64", generic, "linux", "arm64", filepath.Join(dir, "android-mcp-linux-arm64")},
		{"linux-amd64", generic, "linux", "amd64", filepath.Join(dir, "android-mcp-linux-amd64")},
		{"windows-arm64", generic, "windows", "arm64", filepath.Join(dir, "android-mcp-windows-arm64.exe")},
		{"windows-amd64", generic, "windows", "amd64", filepath.Join(dir, "android-mcp-windows-amd64.exe")},
		{"windows-from-cmd", filepath.Join(dir, "android-mcp.cmd"), "windows", "amd64", filepath.Join(dir, "android-mcp-windows-amd64.exe")},
		{"explicit-platform-preserved", filepath.Join(dir, "android-mcp-linux-amd64"), "darwin", "arm64", filepath.Join(dir, "android-mcp-linux-amd64")},
		{"single-binary-untouched", filepath.Join(dir, "single-mcp"), "darwin", "arm64", filepath.Join(dir, "single-mcp")},
		{"windows-cmd-fallback", filepath.Join(dir, "winonly"), "windows", "amd64", filepath.Join(dir, "winonly.cmd")},
		{"bare-path-command", "npx", "darwin", "arm64", "npx"},
		{"unexpanded-placeholder", "${TOOLS_DIR}/android-mcp", "darwin", "arm64", "${TOOLS_DIR}/android-mcp"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := ResolveMCPCommand(tc.cmd, tc.goos, tc.goarch); got != tc.want {
				t.Fatalf("ResolveMCPCommand(%q, %q, %q) = %q, want %q", tc.cmd, tc.goos, tc.goarch, got, tc.want)
			}
		})
	}

	_, err := resolveMCPExecutable("android-mcp", generic, "freebsd", "amd64")
	if err == nil || !strings.Contains(err.Error(), "freebsd/amd64") || !strings.Contains(err.Error(), "darwin-arm64") {
		t.Fatalf("expected actionable unsupported-platform error, got: %v", err)
	}
	if got, err := resolveMCPExecutable("single-mcp", filepath.Join(dir, "single-mcp"), "freebsd", "amd64"); err != nil || got != filepath.Join(dir, "single-mcp") {
		t.Fatalf("single-binary MCP should not error on platform check: got=%q err=%v", got, err)
	}
}
