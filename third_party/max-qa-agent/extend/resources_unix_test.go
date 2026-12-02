//go:build unix

package extend

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"syscall"
	"testing"
)

func countDescriptors() (int, error) {
	directory, err := os.Open("/dev/fd")
	if err != nil {
		return 0, err
	}
	names, readErr := directory.Readdirnames(-1)
	return len(names), errors.Join(readErr, directory.Close())
}

func TestSpecialFilesAreNotOpened(t *testing.T) {
	tool, dir := testTool(t)
	if err := syscall.Mkfifo(filepath.Join(dir, "pipe"), 0600); err != nil {
		t.Skipf("FIFO unavailable: %v", err)
	}
	testFailure(t, tool, "read", map[string]any{"filePath": "pipe"}, "UNSUPPORTED_FILE_TYPE", "none")
	testFailure(t, tool, "copy", map[string]any{"sourcePath": "pipe", "targetPath": "copy.txt"}, "NOT_A_FILE", "none")
	testFailure(t, tool, "remove", map[string]any{"path": "pipe"}, "NOT_A_FILE", "none")
	info := testCall[statResult](t, tool, "stat", map[string]any{"filePath": "pipe"})
	if info.Type != "other" {
		t.Fatal(info)
	}
}

func TestFileDescriptorsRemainBounded(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "source\n")
	testCall[textPage](t, tool, "read", map[string]any{"filePath": "source.txt"})
	before, err := countDescriptors()
	if err != nil {
		t.Skipf("descriptor enumeration unavailable: %v", err)
	}
	for range 30 {
		testCall[textPage](t, tool, "read", map[string]any{"filePath": "source.txt"})
		testCall[directoryPage](t, tool, "read", map[string]any{"filePath": "."})
		testCall[statResult](t, tool, "stat", map[string]any{"filePath": "source.txt", "includeHash": true})
		testCall[globResult](t, tool, "glob", map[string]any{"pattern": "**/*"})
		testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "source", "beforeContext": 1, "afterContext": 1})
		testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "empty"})
		testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "empty"})
		copied := testCall[mutationResult](t, tool, "copy", map[string]any{"sourcePath": "source.txt", "targetPath": "copy.txt"})
		testCall[mutationResult](t, tool, "write", map[string]any{
			"filePath": "copy.txt", "mode": "overwrite", "content": "source\n", "expectedHash": copied.AfterHash,
		})
		testCall[mutationResult](t, tool, "edit", map[string]any{"filePath": "copy.txt", "oldString": "source", "newString": "changed"})
		testCall[patchResult](t, tool, "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Delete File: copy.txt\n*** End Patch"})
		testFailure(t, tool, "read", map[string]any{"filePath": "absent.txt"}, "FILE_NOT_FOUND", "none")
	}
	after, err := countDescriptors()
	if err != nil {
		t.Fatal(err)
	}
	if after > before+2 {
		t.Fatalf("file descriptors grew from %d to %d", before, after)
	}
}

func TestCommittedMutationErrorReceiptsAgree(t *testing.T) {
	tool, dir := testTool(t)
	root, err := os.OpenRoot(dir)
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
	_, failed := tool.mkdir(context.Background(), root, `{"path":"new","parents":false}`)
	assertFailureReceipt(t, failed, "applied", true)
	if failed.Code != "ACCESS_DENIED" {
		t.Fatalf("unexpected failure after commit: %v", failed)
	}
	if info, err := os.Stat(filepath.Join(dir, "new")); err != nil || !info.IsDir() {
		t.Fatalf("committed directory is missing: %v", err)
	}
}

func TestReadOnlyRootDescriptorsRemainBounded(t *testing.T) {
	tool, _, extra, _ := testReadOnlyTool(t)
	writeFixture(t, extra, "source.txt", "reference\n")
	writeFixture(t, extra, "binary.txt", "a\x00b")
	before, err := countDescriptors()
	if err != nil {
		t.Skipf("descriptor enumeration unavailable: %v", err)
	}
	for range 30 {
		testCall[textPage](t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "source.txt")})
		testCall[directoryPage](t, tool, "read", map[string]any{"filePath": extra})
		testCall[statResult](t, tool, "stat", map[string]any{"filePath": filepath.Join(extra, "source.txt"), "includeHash": true})
		testCall[globResult](t, tool, "glob", map[string]any{"path": extra, "pattern": "**/*"})
		testCall[grepResult](t, tool, "grep", map[string]any{"path": extra, "pattern": "reference"})
		copied := testCall[mutationResult](t, tool, "copy", map[string]any{
			"sourcePath": filepath.Join(extra, "source.txt"), "targetPath": "copy.txt",
		})
		testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "copy.txt", "expectedHash": copied.AfterHash})
		testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "absent.txt")}, "FILE_NOT_FOUND", "none")
		testFailure(t, tool, "copy", map[string]any{
			"sourcePath": filepath.Join(extra, "binary.txt"), "targetPath": "bad.txt",
		}, "UNSUPPORTED_FILE_TYPE", "none")
	}
	after, err := countDescriptors()
	if err != nil {
		t.Fatal(err)
	}
	if after > before+2 {
		t.Fatalf("read-only root descriptors grew from %d to %d", before, after)
	}
}
