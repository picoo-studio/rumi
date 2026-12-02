//go:build unix

package extend

import (
	"context"
	"os"
	"path/filepath"
	"testing"
)

type fileHookCheckContext struct {
	context.Context
	check func()
}

func (c fileHookCheckContext) Err() error {
	c.check()
	return c.Context.Err()
}

func TestFileHooksCompletedMoveSyncFailure(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "source")
	sourceDir := dir
	t.Cleanup(func() {
		if err := os.Chmod(sourceDir, 0755); err != nil {
			t.Error(err)
		}
	})
	if err := os.Chmod(sourceDir, 0300); err != nil {
		t.Fatal(err)
	}
	probe, err := os.Open(sourceDir)
	if err == nil {
		if err := probe.Close(); err != nil {
			t.Fatal(err)
		}
		t.Skip("directory read permissions are not enforced for this user")
	}
	if !os.IsPermission(err) {
		t.Fatal(err)
	}
	if err := os.Chmod(sourceDir, 0755); err != nil {
		t.Fatal(err)
	}
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	root, err := os.OpenRoot(tool.WorkDir())
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	events := tool.newFileEvents("apply_patch", "move-sync-failed")
	changed := false
	ctx := context.WithValue(fileHookCheckContext{Context: context.Background(), check: func() {
		if changed {
			return
		}
		if _, err := os.Stat(filepath.Join(dir, "dest/file.txt")); err == nil {
			if err := os.Chmod(sourceDir, 0300); err != nil {
				t.Fatal(err)
			}
			changed = true
		}
	}}, fileEventsKey{}, events)
	_, failed := tool.applyPatch(ctx, root, `{"patchText":"*** Begin Patch\n*** Update File: source.txt\n*** Move to: dest/file.txt\n*** End Patch"}`)
	if !changed || failed == nil || failed.Code != "ACCESS_DENIED" || failed.Effect != "partial" {
		t.Fatalf("expected completed move with failed source directory sync: %v", failed)
	}
	events.dispatch(failed, true)
	expectHookEvents(t, log,
		FileEvent{Operation: FileCreate, Action: "apply_patch", CallID: "move-sync-failed",
			Path: filepath.Join(tool.WorkDir(), "dest"), IsDir: true, CallEffect: "partial",
			ErrorCode: failed.Code, ErrorMessage: failed.Message},
		FileEvent{Operation: FileMove, Action: "apply_patch", CallID: "move-sync-failed",
			Path: filepath.Join(tool.WorkDir(), "source.txt"), TargetPath: filepath.Join(tool.WorkDir(), "dest/file.txt"),
			BeforeHash: digest([]byte("source")), AfterHash: digest([]byte("source")),
			CallEffect: "partial", ErrorCode: failed.Code, ErrorMessage: failed.Message},
	)
	assertDisk(t, dir, "dest/file.txt", "source")
	if _, err := os.Stat(filepath.Join(sourceDir, "source.txt")); !os.IsNotExist(err) {
		t.Fatalf("move source was not removed: %v", err)
	}
}

func TestFileHooksCommittedSyncFailure(t *testing.T) {
	tool, dir := testTool(t)
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	root, err := os.OpenRoot(tool.WorkDir())
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	t.Cleanup(func() {
		if err := os.Chmod(dir, 0700); err != nil {
			t.Error(err)
		}
	})
	if err := os.Chmod(dir, 0300); err != nil {
		t.Fatal(err)
	}
	probe, err := os.Open(dir)
	if err == nil {
		if err := probe.Close(); err != nil {
			t.Fatal(err)
		}
		t.Skip("directory read permissions are not enforced for this user")
	}
	if !os.IsPermission(err) {
		t.Fatal(err)
	}
	events := tool.newFileEvents("mkdir", "sync-failed")
	ctx := context.WithValue(context.Background(), fileEventsKey{}, events)
	_, failed := tool.mkdir(ctx, root, `{"path":"committed","parents":false}`)
	if failed == nil || failed.Code != "ACCESS_DENIED" || failed.Effect != "applied" {
		t.Fatalf("expected post-commit sync failure: %v", failed)
	}
	events.dispatch(failed, true)
	expectHookEvents(t, log, FileEvent{
		Operation: FileCreate, Action: "mkdir", CallID: "sync-failed", Path: filepath.Join(tool.WorkDir(), "committed"),
		IsDir: true, CallEffect: "applied", ErrorCode: failed.Code, ErrorMessage: failed.Message,
	})
	if info, err := os.Stat(filepath.Join(dir, "committed")); err != nil || !info.IsDir() {
		t.Fatalf("reported directory does not exist: %v", err)
	}
}
