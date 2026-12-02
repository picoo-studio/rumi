package extend

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"
)

func TestNewMutationsReplayAndShareGate(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "source")
	for _, request := range []struct {
		id, action string
		args       any
	}{
		{"mkdir-id", "mkdir", map[string]any{"path": "empty"}},
		{"remove-id", "remove", map[string]any{"path": "empty"}},
		{"copy-id", "copy", map[string]any{"sourcePath": "source.txt", "targetPath": "copy.txt"}},
	} {
		args := testArguments(t, request.args)
		first, err := tool.Execute(request.action, request.id, args, time.Second)
		if err != nil {
			t.Fatal(err)
		}
		second, err := tool.Execute(request.action, request.id, args, time.Second)
		if err != nil || second != first {
			t.Fatalf("%s replay: %v", request.action, err)
		}
	}
	modificationGate <- struct{}{}
	defer func() { <-modificationGate }()
	for _, action := range []string{"write", "edit", "apply_patch", "mkdir", "remove", "copy"} {
		_, err := tool.Execute(action, "", `{}`, 5*time.Millisecond)
		var failed *ToolError
		if !errors.As(err, &failed) || failed.Code != "TIMEOUT" || failed.Effect != "none" {
			t.Fatalf("%s did not wait for the shared gate: %v", action, err)
		}
	}
	testCall[statResult](t, tool, "stat", map[string]any{"filePath": "source.txt"})
}

func TestCursorAndReplayCacheBounds(t *testing.T) {
	tool, _ := testTool(t)
	first, failed := tool.saveCursor(readCursor{kind: "text", path: "text.txt"})
	if failed != nil {
		t.Fatal(failed)
	}
	for range maxCursors {
		if _, failed := tool.saveCursor(readCursor{kind: "text", path: "text.txt"}); failed != nil {
			t.Fatal(failed)
		}
	}
	if len(tool.cursors) != maxCursors {
		t.Fatal("cursor cache exceeds limit")
	}
	if _, failed := tool.loadCursor(first, "text.txt", ""); failed == nil || failed.Code != "CURSOR_EXPIRED" {
		t.Fatal("oldest cursor was not evicted")
	}
	for i := range maxCalls {
		record, cached, failed := tool.beginCall(context.Background(), strconv.Itoa(i), "mkdir", `{}`)
		if failed != nil || cached {
			t.Fatalf("begin call: %v", failed)
		}
		record.finished = time.Now()
		close(record.done)
	}
	if _, _, failed := tool.beginCall(context.Background(), "next", "mkdir", `{}`); failed != nil || len(tool.calls) != maxCalls {
		t.Fatalf("replay cache did not evict: %v", failed)
	}
	tool.Close()
	if len(tool.calls) != 0 || len(tool.cursors) != 0 {
		t.Fatal("Close retained cursor or call data")
	}
}

func TestRootReplacementIsRejected(t *testing.T) {
	parent := t.TempDir()
	dir := filepath.Join(parent, "work")
	if err := os.Mkdir(dir, 0755); err != nil {
		t.Fatal(err)
	}
	tool, err := NewFileTool(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer tool.Close()
	writeFixture(t, dir, "text.txt", "content")
	if err := os.Rename(dir, filepath.Join(parent, "old")); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(dir, 0755); err != nil {
		t.Fatal(err)
	}
	for _, action := range []string{"read", "stat", "mkdir", "remove", "copy", "apply_patch"} {
		testFailure(t, tool, action, `{}`, "WORKDIR_CHANGED", "none")
	}
	assertDisk(t, filepath.Join(parent, "old"), "text.txt", "content")
}
