package main

import (
	"agent/core"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestCaseReferenceCopySurvivesResumeAndSourceRemoval(t *testing.T) {
	sourceDir := t.TempDir()
	source := filepath.Join(sourceDir, "cases.md")
	content := "# Cases\nCASE-01: verify order sorting\n"
	if err := os.WriteFile(source, []byte(content), 0600); err != nil {
		t.Fatal(err)
	}
	config := core.Config{Skills: t.TempDir(), ReadOnlyDirs: []string{sourceDir}}
	sessionDir := t.TempDir()
	var tools *core.ToolManager
	hook := func(tm *core.ToolManager, pm *core.PluginManager) {
		defaultBuilderHook(config)(tm, pm)
		tools = tm
	}
	session := core.NewSession(sessionDir, config, hook, nil)
	t.Cleanup(func() { session.Close() })
	call := func(action string, args any) (string, error) {
		t.Helper()
		body, err := json.Marshal(args)
		if err != nil {
			t.Fatal(err)
		}
		return tools.Call(action, "", string(body), time.Minute)
	}
	if _, err := call("file_read", map[string]any{"filePath": source}); err != nil {
		t.Fatal(err)
	}
	if _, err := call("file_copy", map[string]any{"sourcePath": source, "targetPath": "case-input/cases.md"}); err != nil {
		t.Fatal(err)
	}
	if _, err := call("file_write", map[string]any{"filePath": source, "content": "bad"}); err == nil {
		t.Fatal("configured case source became writable")
	}
	if _, err := call("file_read", map[string]any{"filePath": filepath.Join(t.TempDir(), "outside.md")}); err == nil {
		t.Fatal("unconfigured directory became readable")
	}
	session.Close()
	if err := os.Remove(source); err != nil {
		t.Fatal(err)
	}
	session = core.ResumeSession(sessionDir, config, hook, nil)
	output, err := call("file_read", map[string]any{"filePath": "case-input/cases.md"})
	if err != nil {
		t.Fatal(err)
	}
	var page struct {
		Content string `json:"content"`
	}
	if err := json.Unmarshal([]byte(output), &page); err != nil || page.Content != content {
		t.Fatalf("case evidence lost after resume: %s (%v)", output, err)
	}
	_, err = call("file_read", map[string]any{"filePath": source})
	if err == nil || !strings.Contains(err.Error(), "FILE_NOT_FOUND") {
		t.Fatalf("missing source was hidden: %v", err)
	}
}
