package extend

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func testTool(t *testing.T) (*FileTool, string) {
	t.Helper()
	dir := t.TempDir()
	tool, err := NewFileTool(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(tool.Close)
	return tool, dir
}

func testArguments(t *testing.T, args any) string {
	t.Helper()
	if raw, ok := args.(string); ok {
		return raw
	}
	data, err := json.Marshal(args)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}

func testCall[T any](t *testing.T, tool *FileTool, action string, args any) T {
	t.Helper()
	output, err := tool.Execute(action, "", testArguments(t, args), 30*time.Second)
	if err != nil {
		t.Fatalf("%s: %v", action, err)
	}
	var result T
	if err := json.Unmarshal([]byte(output), &result); err != nil {
		t.Fatalf("%s: invalid result %q: %v", action, output, err)
	}
	return result
}

func testFailure(t *testing.T, tool *FileTool, action string, args any, code, effect string) *ToolError {
	t.Helper()
	output, err := tool.Execute(action, "", testArguments(t, args), 30*time.Second)
	var failed *ToolError
	if !errors.As(err, &failed) {
		t.Fatalf("%s: expected %s, got output=%s error=%v", action, code, output, err)
	}
	if failed.Code != code || failed.Effect != effect || output != failed.Error() {
		t.Fatalf("%s: expected %s/%s, got %s", action, code, effect, output)
	}
	return failed
}

func writeFixture(t *testing.T, dir, name, content string) {
	t.Helper()
	path := filepath.Join(dir, name)
	if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(content), 0644); err != nil {
		t.Fatal(err)
	}
}

func assertDisk(t *testing.T, dir, name, want string) {
	t.Helper()
	data, err := os.ReadFile(filepath.Join(dir, name))
	if err != nil {
		t.Fatal(err)
	}
	if string(data) != want {
		t.Fatalf("%s: got %q; want %q", name, data, want)
	}
}

func TestArgumentValidation(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "original\n")
	for _, args := range []string{
		`[]`, `null`, `{} {}`, `{"filePath":null}`, `{"filePath":"text.txt","limit":"1"}`,
		`{"filePath":"text.txt","limit":0}`, `{"filePath":"text.txt","unknown":true}`,
		`{"filePath":"text.txt","filePath":"other.txt"}`, `{"filePath":"text.txt","cursor":"","offset":1}`,
	} {
		t.Run(args, func(t *testing.T) {
			testFailure(t, tool, "read", args, "INVALID_ARGUMENTS", "none")
		})
	}
	testFailure(t, tool, "read", map[string]any{"filePath": "../outside"}, "PATH_OUTSIDE_WORKDIR", "none")
	missing := testFailure(t, tool, "read", map[string]any{"filePath": "missing"}, "FILE_NOT_FOUND", "none")
	if !errors.Is(missing, os.ErrNotExist) {
		t.Fatal("structured file error lost its underlying cause")
	}
	testFailure(t, tool, "edit", map[string]any{"filePath": "text.txt", "oldString": "", "newString": "x"}, "INVALID_ARGUMENTS", "none")
	testFailure(t, tool, "edit", map[string]any{"filePath": "text.txt", "oldString": "x", "newString": "x"}, "NO_CHANGES", "none")
	testFailure(t, tool, "unknown", `{}`, "UNKNOWN_ACTION", "none")
	assertDisk(t, dir, "text.txt", "original\n")
}

func TestPathSpellingAndBoundaries(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "actual/file.txt", "original\n")
	testCall[textPage](t, tool, "read", map[string]any{"filePath": filepath.Join(dir, "actual/file.txt")})
	testCall[textPage](t, tool, "read", map[string]any{"filePath": "actual/../actual/file.txt"})
	if _, err := os.Lstat(filepath.Join(dir, "ACTUAL")); err == nil {
		for _, request := range []struct {
			action string
			args   any
		}{
			{"read", map[string]any{"filePath": "ACTUAL/file.txt"}},
			{"stat", map[string]any{"filePath": "ACTUAL/file.txt"}},
			{"glob", map[string]any{"path": "ACTUAL", "pattern": "**/*"}},
			{"grep", map[string]any{"path": "ACTUAL", "pattern": "original"}},
			{"write", map[string]any{"filePath": "ACTUAL/new.txt", "content": "new"}},
			{"edit", map[string]any{"filePath": "ACTUAL/file.txt", "oldString": "original", "newString": "bad"}},
			{"mkdir", map[string]any{"path": "ACTUAL/new"}},
			{"remove", map[string]any{"path": "ACTUAL/file.txt"}},
			{"copy", map[string]any{"sourcePath": "ACTUAL/file.txt", "targetPath": "copy.txt"}},
			{"apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Delete File: ACTUAL/file.txt\n*** End Patch"}},
		} {
			t.Run(request.action, func(t *testing.T) {
				testFailure(t, tool, request.action, request.args, "PATH_CASE_MISMATCH", "none")
			})
		}
	}
	result := testCall[globResult](t, tool, "glob", map[string]any{"pattern": "**/*.TXT"})
	if result.Count != 0 || !result.Complete {
		t.Fatalf("glob must remain case-sensitive: %+v", result)
	}
	testFailure(t, tool, "mkdir", map[string]any{"path": "."}, "NOT_A_FILE", "none")
	testFailure(t, tool, "remove", map[string]any{"path": "."}, "NOT_A_FILE", "none")
	assertDisk(t, dir, "actual/file.txt", "original\n")
}

func TestLinkRestrictions(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "original\n")
	if err := os.Symlink("source.txt", filepath.Join(dir, "alias.txt")); err != nil {
		t.Skipf("symlinks unavailable: %v", err)
	}
	page := testCall[textPage](t, tool, "read", map[string]any{"filePath": "alias.txt"})
	if page.Content != "original\n" {
		t.Fatal(page)
	}
	info := testCall[statResult](t, tool, "stat", map[string]any{"filePath": "alias.txt"})
	if info.Type != "symlink" {
		t.Fatal(info)
	}
	for _, request := range []struct {
		action string
		args   any
	}{
		{"write", map[string]any{"filePath": "alias.txt", "content": "bad"}},
		{"edit", map[string]any{"filePath": "alias.txt", "oldString": "original", "newString": "bad"}},
		{"remove", map[string]any{"path": "alias.txt"}},
		{"copy", map[string]any{"sourcePath": "alias.txt", "targetPath": "copy.txt"}},
		{"mkdir", map[string]any{"path": "alias.txt/child"}},
	} {
		testFailure(t, tool, request.action, request.args, "SYMLINK_NOT_ALLOWED", "none")
	}
	testFailure(t, tool, "grep", map[string]any{"path": "alias.txt", "pattern": "."}, "SYMLINK_NOT_ALLOWED", "none")
	if err := os.Link(filepath.Join(dir, "source.txt"), filepath.Join(dir, "hard.txt")); err == nil {
		testFailure(t, tool, "remove", map[string]any{"path": "hard.txt", "expectedHash": digest([]byte("original\n"))}, "HARDLINK_NOT_ALLOWED", "none")
	}
	outside := t.TempDir()
	writeFixture(t, outside, "outside.txt", "outside")
	if err := os.Symlink(outside, filepath.Join(dir, "outside")); err != nil {
		t.Fatal(err)
	}
	if _, err := tool.Execute("read", "", `{"filePath":"outside/outside.txt"}`, time.Second); err == nil {
		t.Fatal("read escaped workdir")
	}
	assertDisk(t, dir, "source.txt", "original\n")
}

func TestMutationReplayAndConcurrentAppend(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "log.txt", "start")
	args := testArguments(t, map[string]any{
		"filePath": "log.txt", "mode": "append", "content": "\r\nnext", "expectedHash": digest([]byte("start")),
	})
	var wg sync.WaitGroup
	errorsOut := make(chan error, 8)
	outputs := make(chan string, 8)
	for range 8 {
		wg.Go(func() {
			output, err := tool.Execute("write", "same-call", args, 30*time.Second)
			errorsOut <- err
			outputs <- output
		})
	}
	wg.Wait()
	close(errorsOut)
	close(outputs)
	for err := range errorsOut {
		if err != nil {
			t.Fatal(err)
		}
	}
	first := ""
	for output := range outputs {
		if first != "" && output != first {
			t.Fatal("replay outputs differ")
		}
		first = output
	}
	assertDisk(t, dir, "log.txt", "start\r\nnext")
	if _, err := tool.Execute("write", "same-call", strings.Replace(args, "next", "other", 1), time.Second); err == nil {
		t.Fatal("reused call ID accepted different arguments")
	}
	second, err := NewFileTool(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer second.Close()
	snapshotHash := digest([]byte("start\r\nnext"))
	concurrentArgs := testArguments(t, map[string]any{"filePath": "log.txt", "mode": "append", "content": "!", "expectedHash": snapshotHash})
	successes := make(chan bool, 2)
	for _, instance := range []*FileTool{tool, second} {
		wg.Go(func() {
			_, err := instance.Execute("write", "", concurrentArgs, 30*time.Second)
			if err != nil {
				var failed *ToolError
				if !errors.As(err, &failed) || failed.Code != "FILE_CHANGED" {
					t.Errorf("unexpected concurrent error: %v", err)
				}
			}
			successes <- err == nil
		})
	}
	wg.Wait()
	close(successes)
	count := 0
	for success := range successes {
		if success {
			count++
		}
	}
	if count != 1 {
		t.Fatalf("successful appends = %d, want 1", count)
	}
	assertDisk(t, dir, "log.txt", "start\r\nnext!")
}

func TestSchemaAndClose(t *testing.T) {
	tool, _ := testTool(t)
	if tool.NameSpace() != "file" || tool.WorkDir() == "" {
		t.Fatal("invalid tool identity")
	}
	descriptors, err := tool.Functions()
	if err != nil {
		t.Fatal(err)
	}
	want := map[string]bool{
		"read": false, "glob": false, "grep": false, "stat": false,
		"write": true, "edit": true, "apply_patch": true, "mkdir": true, "remove": true, "copy": true,
	}
	if len(descriptors) != len(want) {
		t.Fatalf("got %d tools, want %d", len(descriptors), len(want))
	}
	for _, descriptor := range descriptors {
		sideEffect, exists := want[descriptor.Name]
		if !exists || sideEffect != descriptor.SideEffect || descriptor.Strict == nil || *descriptor.Strict {
			t.Fatalf("invalid descriptor: %+v", descriptor)
		}
	}
	tool.Close()
	tool.Close()
	for name := range want {
		testFailure(t, tool, name, `{}`, "TOOL_CLOSED", "none")
	}
}
