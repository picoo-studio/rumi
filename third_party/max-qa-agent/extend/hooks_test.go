package extend

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

func allFileHooks(callback func(FileEvent)) FileHooks {
	return FileHooks{
		OnRead: callback, OnDelete: callback, OnModify: callback,
		OnMove: callback, OnCreate: callback,
	}
}

type fileHookLog struct {
	mu     sync.Mutex
	events []FileEvent
}

func (log *fileHookLog) add(event FileEvent) {
	log.mu.Lock()
	defer log.mu.Unlock()
	log.events = append(log.events, event)
}

func (log *fileHookLog) drain() []FileEvent {
	log.mu.Lock()
	defer log.mu.Unlock()
	events := log.events
	log.events = nil
	return events
}

func expectHookEvents(t *testing.T, log *fileHookLog, want ...FileEvent) {
	t.Helper()
	got := log.drain()
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("hook events:\n got: %+v\nwant: %+v", got, want)
	}
}

func TestFileHooksMutations(t *testing.T) {
	tool, _ := testTool(t)
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	path := func(name string) string { return filepath.Join(tool.WorkDir(), name) }
	created := testCall[mutationResult](t, tool, "write", map[string]any{
		"filePath": "parent/deep/file.txt", "content": "first",
	})
	expectHookEvents(t, log,
		FileEvent{Operation: FileCreate, Action: "write", Path: path("parent"), IsDir: true, CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "write", Path: path("parent/deep"), IsDir: true, CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "write", Path: path("parent/deep/file.txt"), AfterHash: created.AfterHash, CallEffect: "applied"},
	)
	appended := testCall[mutationResult](t, tool, "write", map[string]any{
		"filePath": "parent/deep/file.txt", "mode": "append", "content": " second", "expectedHash": created.AfterHash,
	})
	expectHookEvents(t, log, FileEvent{
		Operation: FileModify, Action: "write", Path: path("parent/deep/file.txt"),
		BeforeHash: created.AfterHash, AfterHash: appended.AfterHash, CallEffect: "applied",
	})
	edited := testCall[mutationResult](t, tool, "edit", map[string]any{
		"filePath": "parent/deep/file.txt", "oldString": "second", "newString": "third",
	})
	expectHookEvents(t, log, FileEvent{
		Operation: FileModify, Action: "edit", Path: path("parent/deep/file.txt"),
		BeforeHash: appended.AfterHash, AfterHash: edited.AfterHash, CallEffect: "applied",
	})
	overwritten := testCall[mutationResult](t, tool, "write", map[string]any{
		"filePath": "parent/deep/file.txt", "mode": "overwrite", "content": "replacement", "expectedHash": edited.AfterHash,
	})
	expectHookEvents(t, log, FileEvent{
		Operation: FileModify, Action: "write", Path: path("parent/deep/file.txt"),
		BeforeHash: edited.AfterHash, AfterHash: overwritten.AfterHash, CallEffect: "applied",
	})
	testCall[pathMutationResult](t, tool, "remove", map[string]any{
		"path": "parent/deep/file.txt", "expectedHash": overwritten.AfterHash,
	})
	expectHookEvents(t, log, FileEvent{
		Operation: FileDelete, Action: "remove", Path: path("parent/deep/file.txt"),
		BeforeHash: overwritten.AfterHash, CallEffect: "applied",
	})
	testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "empty", "parents": false})
	expectHookEvents(t, log, FileEvent{Operation: FileCreate, Action: "mkdir", Path: path("empty"), IsDir: true, CallEffect: "applied"})
	testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "empty"})
	expectHookEvents(t, log, FileEvent{Operation: FileDelete, Action: "remove", Path: path("empty"), IsDir: true, CallEffect: "applied"})
	testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "new/deep"})
	expectHookEvents(t, log,
		FileEvent{Operation: FileCreate, Action: "mkdir", Path: path("new"), IsDir: true, CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "mkdir", Path: path("new/deep"), IsDir: true, CallEffect: "applied"},
	)
}

func TestFileHooksBusinessReadsAndCopy(t *testing.T) {
	tool, dir, reference, _ := testReadOnlyTool(t)
	writeFixture(t, reference, "source.txt", "one\ntwo\nthree\n")
	writeFixture(t, dir, "search/a.txt", "no match\n")
	writeFixture(t, dir, "search/empty.txt", "")
	writeFixture(t, dir, "search/skip.txt", "excluded\n")
	writeFixture(t, dir, "search/image.png", "not scanned")
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	source := filepath.Join(reference, "source.txt")
	hash := digest([]byte("one\ntwo\nthree\n"))
	readEvent := FileEvent{Operation: FileRead, Action: "read", Path: source, ReadOnly: true, ContentHash: hash, CallEffect: "none"}
	page := testCall[textPage](t, tool, "read", map[string]any{"filePath": source, "limit": 1})
	expectHookEvents(t, log, readEvent)
	testCall[textPage](t, tool, "read", map[string]any{"filePath": source, "cursor": page.NextCursor})
	expectHookEvents(t, log, readEvent)
	testCall[textPage](t, tool, "read", map[string]any{"filePath": source, "tail": 1})
	expectHookEvents(t, log, readEvent)
	directory := testCall[directoryPage](t, tool, "read", map[string]any{"filePath": "search", "limit": 1})
	dirEvent := FileEvent{Operation: FileRead, Action: "read", Path: filepath.Join(dir, "search"), IsDir: true, CallEffect: "none"}
	expectHookEvents(t, log, dirEvent)
	testCall[directoryPage](t, tool, "read", map[string]any{"filePath": "search", "cursor": directory.NextCursor})
	expectHookEvents(t, log, dirEvent)
	testCall[statResult](t, tool, "stat", map[string]any{"filePath": source})
	testCall[globResult](t, tool, "glob", map[string]any{"path": reference, "pattern": "**/*"})
	expectHookEvents(t, log)
	testCall[statResult](t, tool, "stat", map[string]any{"filePath": source, "includeHash": true})
	expectHookEvents(t, log, FileEvent{
		Operation: FileRead, Action: "stat", Path: source, ReadOnly: true, ContentHash: hash, CallEffect: "none",
	})
	testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "absent", "path": "search", "include": "{a,empty}.txt"})
	expectHookEvents(t, log,
		FileEvent{Operation: FileRead, Action: "grep", Path: filepath.Join(dir, "search/a.txt"), CallEffect: "none"},
		FileEvent{Operation: FileRead, Action: "grep", Path: filepath.Join(dir, "search/empty.txt"), CallEffect: "none"},
	)
	copied := testCall[mutationResult](t, tool, "copy", map[string]any{"sourcePath": source, "targetPath": "copied/file.txt"})
	expectHookEvents(t, log,
		FileEvent{Operation: FileRead, Action: "copy", Path: source, ReadOnly: true, ContentHash: hash, CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "copy", Path: filepath.Join(dir, "copied"), IsDir: true, CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "copy", Path: filepath.Join(dir, "copied/file.txt"), AfterHash: hash, CallEffect: "applied"},
	)
	testCall[mutationResult](t, tool, "copy", map[string]any{
		"sourcePath": source, "targetPath": "copied/file.txt", "mode": "overwrite", "targetExpectedHash": copied.AfterHash,
	})
	expectHookEvents(t, log,
		FileEvent{Operation: FileRead, Action: "copy", Path: source, ReadOnly: true, ContentHash: hash, CallEffect: "applied"},
		FileEvent{Operation: FileModify, Action: "copy", Path: filepath.Join(dir, "copied/file.txt"),
			BeforeHash: hash, AfterHash: hash, CallEffect: "applied"},
	)
}

func TestFileHooksPatchOperations(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "update.txt", "old\n")
	writeFixture(t, dir, "move.txt", "before\n")
	writeFixture(t, dir, "delete.txt", "deleted\n")
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	args := map[string]any{"patchText": "*** Begin Patch\n*** Add File: added.txt\n+added\n" +
		"*** Update File: update.txt\n@@\n-old\n+new\n" +
		"*** Update File: move.txt\n*** Move to: dest/moved.txt\n@@\n-before\n+after\n" +
		"*** Delete File: delete.txt\n*** End Patch"}
	if _, err := tool.Execute("apply_patch", "patch-call", testArguments(t, args), 30*time.Second); err != nil {
		t.Fatal(err)
	}
	path := func(name string) string { return filepath.Join(tool.WorkDir(), name) }
	expectHookEvents(t, log,
		FileEvent{Operation: FileCreate, Action: "apply_patch", CallID: "patch-call", Path: path("added.txt"),
			AfterHash: digest([]byte("added\n")), CallEffect: "applied"},
		FileEvent{Operation: FileModify, Action: "apply_patch", CallID: "patch-call", Path: path("update.txt"),
			BeforeHash: digest([]byte("old\n")), AfterHash: digest([]byte("new\n")), CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "apply_patch", CallID: "patch-call", Path: path("dest"), IsDir: true, CallEffect: "applied"},
		FileEvent{Operation: FileMove, Action: "apply_patch", CallID: "patch-call", Path: path("move.txt"),
			TargetPath: path("dest/moved.txt"), BeforeHash: digest([]byte("before\n")), AfterHash: digest([]byte("after\n")), CallEffect: "applied"},
		FileEvent{Operation: FileDelete, Action: "apply_patch", CallID: "patch-call", Path: path("delete.txt"),
			BeforeHash: digest([]byte("deleted\n")), CallEffect: "applied"},
	)
	assertDisk(t, dir, "dest/moved.txt", "after\n")
	if _, err := os.Stat(filepath.Join(dir, "move.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("move source was not removed: %v", err)
	}
}

func TestFileHooksStreamedReadsAndIncompleteGrep(t *testing.T) {
	tool, dir := testTool(t)
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	writeFixture(t, dir, "large.txt", strings.Repeat("a", maxFileBytes+1))
	event := FileEvent{Operation: FileRead, Action: "read", Path: filepath.Join(tool.WorkDir(), "large.txt"), CallEffect: "none"}
	page := testCall[textPage](t, tool, "read", map[string]any{"filePath": "large.txt", "limit": 1})
	if page.ContentHash != nil || page.HashState != "notComputed" || page.FileBytes <= maxFileBytes || page.NextCursor == nil {
		t.Fatal("test did not exercise unhashed, streamed pagination")
	}
	expectHookEvents(t, log, event)
	testCall[textPage](t, tool, "read", map[string]any{"filePath": "large.txt", "cursor": page.NextCursor, "limit": 1})
	expectHookEvents(t, log, event)
	file, err := os.OpenFile(filepath.Join(dir, "large.txt"), os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	_, writeErr := file.WriteAt([]byte{0xff}, 1500)
	if err := errors.Join(writeErr, file.Close()); err != nil {
		t.Fatal(err)
	}
	failed := testFailure(t, tool, "read", map[string]any{"filePath": "large.txt"}, "INVALID_ENCODING", "none")
	event.ErrorCode, event.ErrorMessage = failed.Code, failed.Message
	expectHookEvents(t, log, event)
	file, err = os.OpenFile(filepath.Join(dir, "large.txt"), os.O_WRONLY, 0)
	if err != nil {
		t.Fatal(err)
	}
	_, writeErr = file.WriteAt([]byte{0}, 0)
	if err := errors.Join(writeErr, file.Close()); err != nil {
		t.Fatal(err)
	}
	failed = testFailure(t, tool, "read", map[string]any{"filePath": "large.txt"}, "UNSUPPORTED_FILE_TYPE", "none")
	event.ErrorCode, event.ErrorMessage = failed.Code, failed.Message
	expectHookEvents(t, log, event)
	writeFixture(t, dir, "search/a.txt", "hit\nhit\nhit\n")
	writeFixture(t, dir, "search/b.txt", "not reached\n")
	result := testCall[grepResult](t, tool, "grep", map[string]any{"path": "search", "pattern": "hit", "limit": 1})
	if result.Complete || result.ScannedFiles != 1 {
		t.Fatal("test did not exercise an incomplete scan")
	}
	expectHookEvents(t, log, FileEvent{
		Operation: FileRead, Action: "grep", Path: filepath.Join(tool.WorkDir(), "search/a.txt"), CallEffect: "none",
	})
	writeFixture(t, dir, "invalid.txt", "a\x00b")
	result = testCall[grepResult](t, tool, "grep", map[string]any{"path": "invalid.txt", "pattern": "a"})
	if len(result.Issues) != 1 {
		t.Fatal("test did not exercise discarded binary content")
	}
	expectHookEvents(t, log, FileEvent{
		Operation: FileRead, Action: "grep", Path: filepath.Join(tool.WorkDir(), "invalid.txt"), CallEffect: "none",
	})
}

func TestFileHooksFailuresAndReplay(t *testing.T) {
	tool, dir, reference, _ := testReadOnlyTool(t)
	writeFixture(t, dir, "existing.txt", "unchanged")
	writeFixture(t, reference, "source.txt", "source")
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	testFailure(t, tool, "read", map[string]any{"filePath": "missing"}, "FILE_NOT_FOUND", "none")
	testFailure(t, tool, "write", map[string]any{"filePath": "existing.txt", "content": "bad"}, "FILE_EXISTS", "none")
	testFailure(t, tool, "edit", map[string]any{"filePath": "existing.txt", "oldString": "same", "newString": "same"}, "NO_CHANGES", "none")
	testFailure(t, tool, "edit", map[string]any{"filePath": "existing.txt", "oldString": "absent", "newString": "new"}, "TEXT_NOT_FOUND", "none")
	testFailure(t, tool, "remove", map[string]any{"path": filepath.Join(reference, "source.txt")}, "READ_ONLY_PATH", "none")
	testFailure(t, tool, "write", map[string]any{"filePath": "../outside", "content": "bad"}, "PATH_OUTSIDE_WORKDIR", "none")
	testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Add File: new.txt\n+new\n*** Delete File: missing.txt\n*** End Patch",
	}, "FILE_NOT_FOUND", "none")
	expectHookEvents(t, log)
	failed := testFailure(t, tool, "copy", map[string]any{
		"sourcePath": filepath.Join(reference, "source.txt"), "targetPath": "existing.txt",
	}, "FILE_EXISTS", "none")
	expectHookEvents(t, log, FileEvent{
		Operation: FileRead, Action: "copy", Path: filepath.Join(reference, "source.txt"),
		ReadOnly: true, ContentHash: digest([]byte("source")), CallEffect: "none",
		ErrorCode: failed.Code, ErrorMessage: failed.Message,
	})
	writeFixture(t, dir, "invalid.txt", "a\x00b")
	failed = testFailure(t, tool, "read", map[string]any{"filePath": "invalid.txt"}, "UNSUPPORTED_FILE_TYPE", "none")
	expectHookEvents(t, log, FileEvent{
		Operation: FileRead, Action: "read", Path: filepath.Join(dir, "invalid.txt"),
		ContentHash: digest([]byte("a\x00b")), CallEffect: "none", ErrorCode: failed.Code, ErrorMessage: failed.Message,
	})
	args := `{"filePath":"once.txt","content":"once"}`
	var group sync.WaitGroup
	for range 8 {
		group.Go(func() {
			if _, err := tool.Execute("write", "same-call", args, 30*time.Second); err != nil {
				t.Error(err)
			}
		})
	}
	group.Wait()
	expectHookEvents(t, log, FileEvent{
		Operation: FileCreate, Action: "write", CallID: "same-call", Path: filepath.Join(dir, "once.txt"),
		AfterHash: digest([]byte("once")), CallEffect: "applied",
	})
	if _, err := tool.Execute("write", "same-call", args, 30*time.Second); err != nil {
		t.Fatal(err)
	}
	if _, err := tool.Execute("write", "same-call", `{"filePath":"other.txt","content":"bad"}`, 30*time.Second); err == nil {
		t.Fatal("expected conflicting replay error")
	}
	expectHookEvents(t, log)
}

func TestFileHooksPartialEffects(t *testing.T) {
	for _, action := range []string{"mkdir", "copy", "apply_patch"} {
		t.Run(action, func(t *testing.T) {
			tool, dir := testTool(t)
			writeFixture(t, dir, "source.txt", "source")
			log := &fileHookLog{}
			tool.SetHooks(allFileHooks(log.add))
			root, err := os.OpenRoot(tool.WorkDir())
			if err != nil {
				t.Fatal(err)
			}
			defer root.Close()
			events := tool.newFileEvents(action, "partial")
			ctx := context.WithValue(cancelAfterDirectoryContext{
				Context: context.Background(), path: filepath.Join(dir, "created"),
			}, fileEventsKey{}, events)
			var failed *ToolError
			switch action {
			case "mkdir":
				_, failed = tool.mkdir(ctx, root, `{"path":"created/deep"}`)
			case "copy":
				_, failed = tool.copy(ctx, root, `{"sourcePath":"source.txt","targetPath":"created/deep/copy.txt"}`)
			case "apply_patch":
				_, failed = tool.applyPatch(ctx, root, `{"patchText":"*** Begin Patch\n*** Add File: created/deep/file.txt\n+new\n*** End Patch"}`)
			}
			if failed == nil || failed.Code != "CANCELLED" || failed.Effect != "partial" {
				t.Fatalf("expected partial cancellation: %v", failed)
			}
			events.dispatch(failed, true)
			want := []FileEvent{}
			if action == "copy" {
				want = append(want, FileEvent{
					Operation: FileRead, Action: action, CallID: "partial", Path: filepath.Join(tool.WorkDir(), "source.txt"),
					ContentHash: digest([]byte("source")), CallEffect: "partial", ErrorCode: failed.Code, ErrorMessage: failed.Message,
				})
			}
			want = append(want, FileEvent{
				Operation: FileCreate, Action: action, CallID: "partial", Path: filepath.Join(tool.WorkDir(), "created"),
				IsDir: true, CallEffect: "partial", ErrorCode: failed.Code, ErrorMessage: failed.Message,
			})
			expectHookEvents(t, log, want...)
		})
	}
}

func TestFileHooksPartialMoveAndPatch(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "source")
	log := &fileHookLog{}
	tool.SetHooks(allFileHooks(log.add))
	root, err := os.OpenRoot(tool.WorkDir())
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	events := tool.newFileEvents("apply_patch", "partial-move")
	ctx := context.WithValue(cancelAfterDirectoryContext{
		Context: context.Background(), path: filepath.Join(dir, "target.txt"),
	}, fileEventsKey{}, events)
	_, failed := tool.applyPatch(ctx, root, `{"patchText":"*** Begin Patch\n*** Update File: source.txt\n*** Move to: target.txt\n*** Add File: skipped.txt\n+skipped\n*** End Patch"}`)
	if failed == nil || failed.Effect != "partial" || failed.Code != "CANCELLED" {
		t.Fatalf("expected interrupted move: %v", failed)
	}
	events.dispatch(failed, true)
	expectHookEvents(t, log, FileEvent{
		Operation: FileCreate, Action: "apply_patch", CallID: "partial-move", Path: filepath.Join(tool.WorkDir(), "target.txt"),
		AfterHash: digest([]byte("source")), CallEffect: "partial", ErrorCode: failed.Code, ErrorMessage: failed.Message,
	})
	assertDisk(t, dir, "source.txt", "source")
	assertDisk(t, dir, "target.txt", "source")
	if _, err := os.Stat(filepath.Join(dir, "skipped.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("remaining operation executed: %v", err)
	}
	operations, failed := parsePatch("*** Begin Patch\n*** Add File: first.txt\n+first\n*** Add File: second.txt\n+second\n*** End Patch")
	if failed != nil {
		t.Fatal(failed)
	}
	plans, failed := tool.preparePatch(context.Background(), root, operations, nil)
	if failed != nil {
		t.Fatal(failed)
	}
	writeFixture(t, dir, "second.txt", "external")
	events = tool.newFileEvents("apply_patch", "partial-batch")
	_, failed = executePatch(context.WithValue(context.Background(), fileEventsKey{}, events), root, plans)
	if failed == nil || failed.Effect != "partial" {
		t.Fatalf("expected partial batch: %v", failed)
	}
	events.dispatch(failed, true)
	expectHookEvents(t, log, FileEvent{
		Operation: FileCreate, Action: "apply_patch", CallID: "partial-batch", Path: filepath.Join(tool.WorkDir(), "first.txt"),
		AfterHash: digest([]byte("first\n")), CallEffect: "partial", ErrorCode: failed.Code, ErrorMessage: failed.Message,
	})
}

func TestFileHooksReentrancyAndReplacement(t *testing.T) {
	tool, dir := testTool(t)
	oldLog, newLog := &fileHookLog{}, &fileHookLog{}
	args := `{"filePath":"parent/outer.txt","content":"outer"}`
	tool.SetHooks(FileHooks{OnCreate: func(event FileEvent) {
		oldLog.add(event)
		if event.IsDir {
			tool.SetHooks(allFileHooks(newLog.add))
			if _, err := tool.Execute("write", "outer", args, time.Second); err != nil {
				t.Error(err)
			}
			if _, err := tool.Execute("write", "inner", `{"filePath":"inner.txt","content":"inner"}`, time.Second); err != nil {
				t.Error(err)
			}
		}
	}})
	done := make(chan error, 1)
	go func() {
		_, err := tool.Execute("write", "outer", args, time.Second)
		done <- err
	}()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("callback reentry deadlocked")
	}
	expectHookEvents(t, oldLog,
		FileEvent{Operation: FileCreate, Action: "write", CallID: "outer", Path: filepath.Join(tool.WorkDir(), "parent"), IsDir: true, CallEffect: "applied"},
		FileEvent{Operation: FileCreate, Action: "write", CallID: "outer", Path: filepath.Join(tool.WorkDir(), "parent/outer.txt"),
			AfterHash: digest([]byte("outer")), CallEffect: "applied"},
	)
	expectHookEvents(t, newLog, FileEvent{
		Operation: FileCreate, Action: "write", CallID: "inner", Path: filepath.Join(tool.WorkDir(), "inner.txt"),
		AfterHash: digest([]byte("inner")), CallEffect: "applied",
	})
	assertDisk(t, dir, "parent/outer.txt", "outer")
	assertDisk(t, dir, "inner.txt", "inner")
	tool.SetHooks(FileHooks{})
	testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "disabled"})
	expectHookEvents(t, newLog)
	tool.SetHooks(FileHooks{OnCreate: func(FileEvent) { tool.Close() }})
	done = make(chan error, 1)
	go func() {
		_, err := tool.Execute("mkdir", "", `{"path":"closing"}`, time.Second)
		done <- err
	}()
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Close from callback deadlocked")
	}
	testFailure(t, tool, "read", map[string]any{"filePath": "."}, "TOOL_CLOSED", "none")
}

func TestFileHooksConcurrentRegistrationAndIsolation(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "source")
	other, _ := testTool(t)
	var count atomic.Int64
	hooks := FileHooks{OnRead: func(FileEvent) { count.Add(1) }}
	tool.SetHooks(hooks)
	testCall[directoryPage](t, other, "read", map[string]any{"filePath": "."})
	if count.Load() != 0 {
		t.Fatal("hooks leaked between instances")
	}
	testCall[textPage](t, tool, "read", map[string]any{"filePath": "source.txt"})
	if count.Load() != 1 {
		t.Fatal("read callback was not invoked synchronously")
	}
	var group sync.WaitGroup
	group.Go(func() {
		for range 40 {
			tool.SetHooks(hooks)
			tool.SetHooks(FileHooks{})
		}
	})
	for range 4 {
		group.Go(func() {
			for range 10 {
				if _, err := tool.Execute("read", "", `{"filePath":"source.txt"}`, time.Second); err != nil {
					t.Error(err)
				}
			}
		})
	}
	group.Wait()
}

func TestFileHooksPanicDoesNotPoisonReplay(t *testing.T) {
	tool, dir := testTool(t)
	tool.SetHooks(FileHooks{OnCreate: func(FileEvent) { panic("observer failed") }})
	args := `{"filePath":"committed.txt","content":"committed"}`
	func() {
		defer func() {
			if recovered := recover(); recovered != "observer failed" {
				t.Fatalf("observer panic was lost: %v", recovered)
			}
		}()
		_, _ = tool.Execute("write", "panic-call", args, time.Second)
	}()
	tool.SetHooks(FileHooks{})
	if _, err := tool.Execute("write", "panic-call", args, time.Second); err != nil {
		t.Fatalf("committed replay was poisoned: %v", err)
	}
	assertDisk(t, dir, "committed.txt", "committed")
	testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "after-panic"})
}
