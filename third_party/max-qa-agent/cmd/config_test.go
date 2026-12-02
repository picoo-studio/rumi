package main

import (
	"agent/core"
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func writeTestConfig(t *testing.T, body string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "config.json")
	if err := os.WriteFile(path, []byte(body), 0600); err != nil {
		t.Fatal(err)
	}
	return path
}

func TestLoadConfig(t *testing.T) {
	path := writeTestConfig(t, `{
		"module":{"apiKey":"test-key","baseUrl":"http://localhost:4141","models":["first","second"],"isChatModel":true},
		"dir":"./sessions","skills":"./skills","readOnlyDirs":["./cases"],"env":{"CUSTOM":"value"},
		"localMcp":{
			"local":{"name":"local","command":"./tools/mcp","args":["--work-dir","${SESSION_DIR}"]},
			"path":{"name":"path","command":"npx","args":["-y","server"]},
			"absolute":{"command":"/usr/bin/env"}
		},
		"remoteMcp":{"remote":{"url":"https://example.com/mcp","transport":"sse","headers":{"Authorization":"Bearer test"}}}
	}`)
	config, err := loadConfig(path)
	if err != nil {
		t.Fatal(err)
	}
	wantModel := core.ModelConfig{
		ApiKey: "test-key", BaseUrl: "http://localhost:4141",
		Models: []string{"first", "second"}, IsChatModel: true,
	}
	if !reflect.DeepEqual(config.Module, wantModel) {
		t.Fatalf("model = %#v, want %#v", config.Module, wantModel)
	}
	base := filepath.Dir(path)
	if !reflect.DeepEqual(config.ReadOnlyDirs, []string{filepath.Join(base, "cases")}) {
		t.Fatalf("read-only directories not resolved: %v", config.ReadOnlyDirs)
	}
	if config.Dir != filepath.Join(base, "sessions") || config.Skills != filepath.Join(base, "skills") {
		t.Fatalf("paths were not resolved against config directory: dir=%q, skills=%q", config.Dir, config.Skills)
	}
	local := config.LocalMcp["local"]
	if local.Name != "local" || local.Command != filepath.Join(base, "tools", "mcp") ||
		!reflect.DeepEqual(local.Args, []string{"--work-dir", core.SESSION_DIR}) {
		t.Fatalf("local MCP = %#v", local)
	}
	if config.LocalMcp["path"].Command != "npx" || config.LocalMcp["absolute"].Command != "/usr/bin/env" {
		t.Fatal("PATH commands or absolute command paths were changed")
	}
	if config.Env["CUSTOM"] != "value" {
		t.Fatal("environment was not loaded")
	}
	remote := config.RemoteMcp["remote"]
	if remote.URL != "https://example.com/mcp" || remote.Transport != "sse" ||
		remote.Headers["Authorization"] != "Bearer test" {
		t.Fatalf("remote MCP = %#v", remote)
	}
}

func TestLoadConfigAbsolutePathsAndOptionalFields(t *testing.T) {
	dir := t.TempDir()
	path := writeTestConfig(t, `{
		"module":{"baseUrl":"http://localhost:4141","models":["test"]},
		"dir":"`+dir+`"
	}`)
	config, err := loadConfig(path)
	if err != nil {
		t.Fatal(err)
	}
	if config.Dir != dir || config.Skills != "" || config.Module.IsChatModel {
		t.Fatal("absolute directory or optional defaults were changed")
	}
}

func TestLoadConfigRejectsInvalidInput(t *testing.T) {
	for _, tt := range []struct {
		name string
		body string
		want string
	}{
		{"empty", "", "decode JSON"},
		{"syntax", "{", "decode JSON"},
		{"null", "null", "not null"},
		{"array", "[]", "decode JSON"},
		{"unknown field", `{"moduel":{}}`, "unknown field"},
		{"unknown nested field", `{"module":{"baseURLTypo":"x"}}`, "unknown field"},
		{"multiple objects", `{} {}`, "single JSON object"},
		{"trailing garbage", `{} x`, "trailing JSON"},
		{"missing model", `{}`, "config.module"},
		{"empty models", `{"module":{"baseUrl":"http://localhost","models":[]}}`, "config.module"},
		{"blank base URL", `{"module":{"baseUrl":" ","models":["test"]}}`, "config.module"},
		{"blank model", `{"module":{"baseUrl":"http://localhost","models":[" "]}}`, "empty model names"},
		{"context budget too small", `{"module":{"baseUrl":"http://localhost","models":["test"],"contextMaxBytes":65535},"dir":"data"}`, "contextMaxBytes"},
		{"context budget too large", `{"module":{"baseUrl":"http://localhost","models":["test"],"contextMaxBytes":33554433},"dir":"data"}`, "contextMaxBytes"},
		{"missing dir", `{"module":{"baseUrl":"http://localhost","models":["test"]}}`, "config.dir"},
		{"reserved env", `{"module":{"baseUrl":"http://localhost","models":["test"]},"dir":"data","env":{"SESSION_DIR":"x"}}`, "config.env"},
		{"empty command", `{"module":{"baseUrl":"http://localhost","models":["test"]},"dir":"data","localMcp":{"bad":{}}}`, "command is required"},
		{"empty read root", `{"module":{"baseUrl":"http://localhost","models":["test"]},"dir":"data","readOnlyDirs":[" "]}`, "config.readOnlyDirs"},
	} {
		t.Run(tt.name, func(t *testing.T) {
			path := writeTestConfig(t, tt.body)
			_, err := loadConfig(path)
			if err == nil || !strings.Contains(err.Error(), tt.want) || !strings.Contains(err.Error(), path) {
				t.Fatalf("error = %v, want file path and %q", err, tt.want)
			}
		})
	}
}

func TestLoadConfigMissingFile(t *testing.T) {
	path := filepath.Join(t.TempDir(), "missing.json")
	_, err := loadConfig(path)
	if !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("error = %v, want os.ErrNotExist", err)
	}
}

func TestLoadConfigKnowledge(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.json")
	if err := os.Mkdir(filepath.Join(dir, "knowledge"), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(`{
		"module":{"baseUrl":"http://localhost","models":["test"]},
		"dir":"data","knowledge":"./knowledge"
	}`), 0600); err != nil {
		t.Fatal(err)
	}
	config, err := loadConfig(path)
	if err != nil || config.Knowledge != filepath.Join(dir, "knowledge") {
		t.Fatalf("knowledge path: %q, error: %v", config.Knowledge, err)
	}
	if err := os.Remove(filepath.Join(dir, "knowledge")); err != nil {
		t.Fatal(err)
	}
	if _, err := loadConfig(path); err == nil || !strings.Contains(err.Error(), "config.knowledge") {
		t.Fatalf("missing knowledge directory silently accepted: %v", err)
	}
}

func TestExampleConfigStartsServer(t *testing.T) {
	config, err := loadConfig("../config.example.json")
	if err != nil {
		t.Fatal(err)
	}
	config.Dir = t.TempDir()
	server, err := newSessionServer(config, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer server.Close()
	testAPI(t, server, "GET", "/api/sessions", "", 200)
}

func isBundledAndroidMCPPlatform(goos, goarch string) bool {
	switch goos {
	case "darwin", "linux", "windows":
		return goarch == "arm64" || goarch == "amd64"
	default:
		return false
	}
}

func assertAndroidMCPConnects(t *testing.T, command string, args []string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	client := mcp.NewClient(&mcp.Implementation{Name: "config-regression", Version: "1"}, nil)
	connection, err := client.Connect(ctx, &mcp.CommandTransport{
		Command: exec.CommandContext(ctx, command, args...),
	}, nil)
	if err != nil {
		t.Fatalf("Android MCP (%s) failed to connect: %v", command, err)
	}
	defer connection.Close()
	tools, err := connection.ListTools(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	found := make(map[string]bool)
	for _, tool := range tools.Tools {
		found[tool.Name] = true
	}
	for _, name := range []string{
		"list_devices", "occupy_device", "release_device",
		"observe_ui", "act_node", "search_nodes", "get_node", "is_app_running",
	} {
		if !found[name] {
			t.Errorf("Android MCP (%s) is missing %q", filepath.Base(command), name)
		}
	}
}

func TestExampleAndroidMCPInitializes(t *testing.T) {
	if !isBundledAndroidMCPPlatform(runtime.GOOS, runtime.GOARCH) {
		t.Skipf("no bundled Android MCP binary for %s/%s", runtime.GOOS, runtime.GOARCH)
	}
	config, err := loadConfig("../config.example.json")
	if err != nil {
		t.Fatal(err)
	}
	dir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	local := config.LocalMcp["android-mcp"]
	wantSuffix := "android-mcp-" + runtime.GOOS + "-" + runtime.GOARCH
	if runtime.GOOS == "windows" {
		wantSuffix += ".exe"
	}
	if filepath.Base(local.Command) != wantSuffix {
		t.Fatalf("loadConfig resolved android-mcp command to %q, want basename %q", local.Command, wantSuffix)
	}
	args := append([]string(nil), local.Args...)
	for i := range args {
		args[i] = strings.ReplaceAll(args[i], core.SESSION_DIR, dir)
	}
	assertAndroidMCPConnects(t, local.Command, args)

	if runtime.GOOS == "darwin" || runtime.GOOS == "linux" {
		launcher, err := filepath.Abs("../tools/android-mcp/android-mcp")
		if err != nil {
			t.Fatal(err)
		}
		assertAndroidMCPConnects(t, launcher, args)
	}
}
