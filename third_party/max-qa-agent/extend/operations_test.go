package extend

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestDirectoryOperationsAndRemovalGuards(t *testing.T) {
	tool, dir := testTool(t)
	result := testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "nested/deep"})
	if !result.Committed || len(result.CreatedDirectories) != 2 || result.Effect != "applied" {
		t.Fatal(result)
	}
	testFailure(t, tool, "mkdir", map[string]any{"path": "nested/deep"}, "FILE_EXISTS", "none")
	testCall[pathMutationResult](t, tool, "mkdir", map[string]any{"path": "single", "parents": false})
	testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "single"})
	testFailure(t, tool, "mkdir", map[string]any{"path": "absent/child", "parents": false}, "FILE_NOT_FOUND", "none")
	testFailure(t, tool, "remove", map[string]any{"path": "nested"}, "DIRECTORY_NOT_EMPTY", "none")
	testFailure(t, tool, "remove", map[string]any{"path": "nested/deep", "expectedHash": strings.Repeat("0", 64)}, "INVALID_ARGUMENTS", "none")
	testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "nested/deep"})
	testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "nested"})
	if _, err := os.Stat(filepath.Join(dir, "nested")); !os.IsNotExist(err) {
		t.Fatalf("directory not removed: %v", err)
	}
	writeFixture(t, dir, "text.txt", "keep")
	testFailure(t, tool, "remove", map[string]any{"path": "text.txt"}, "INVALID_ARGUMENTS", "none")
	testFailure(t, tool, "remove", map[string]any{"path": "text.txt", "expectedHash": strings.Repeat("0", 64)}, "FILE_CHANGED", "none")
	assertDisk(t, dir, "text.txt", "keep")
	removed := testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "text.txt", "expectedHash": digest([]byte("keep"))})
	if !removed.Committed || removed.BeforeHash != digest([]byte("keep")) {
		t.Fatal(removed)
	}
}

func TestStatAndCopy(t *testing.T) {
	tool, dir := testTool(t)
	content := "\ufeffa\r\nb\n"
	writeFixture(t, dir, "source.txt", content)
	info := testCall[statResult](t, tool, "stat", map[string]any{"filePath": "source.txt", "includeHash": true})
	if info.Type != "file" || info.Size != int64(len(content)) || info.Mode != "0644" ||
		info.ContentHash == nil || *info.ContentHash != digest([]byte(content)) || info.HashState != "verified" {
		t.Fatal(info)
	}
	testFailure(t, tool, "stat", map[string]any{"filePath": ".", "includeHash": true}, "NOT_A_FILE", "none")
	copyArgs := map[string]any{"sourcePath": "source.txt", "targetPath": "copy/file.txt", "expectedHash": info.ContentHash}
	result := testCall[mutationResult](t, tool, "copy", copyArgs)
	if !result.Committed || result.AfterHash != *info.ContentHash || len(result.CreatedDirectories) != 1 {
		t.Fatal(result)
	}
	assertDisk(t, dir, "copy/file.txt", content)
	testFailure(t, tool, "copy", copyArgs, "FILE_EXISTS", "none")
	testFailure(t, tool, "copy", map[string]any{"sourcePath": "source.txt", "targetPath": "source.txt"}, "CONFLICTING_PATHS", "none")
	testFailure(t, tool, "copy", map[string]any{
		"sourcePath": "source.txt", "targetPath": "copy2.txt", "expectedHash": strings.Repeat("0", 64),
	}, "FILE_CHANGED", "none")
	testFailure(t, tool, "copy", map[string]any{
		"sourcePath": "source.txt", "targetPath": "copy/file.txt", "mode": "overwrite",
	}, "INVALID_ARGUMENTS", "none")
	writeFixture(t, dir, "source.txt", "changed\r\n")
	testFailure(t, tool, "copy", map[string]any{
		"sourcePath": "source.txt", "targetPath": "copy/file.txt", "mode": "overwrite", "targetExpectedHash": strings.Repeat("0", 64),
	}, "FILE_CHANGED", "none")
	assertDisk(t, dir, "copy/file.txt", content)
	testCall[mutationResult](t, tool, "copy", map[string]any{
		"sourcePath": "source.txt", "targetPath": "copy/file.txt", "mode": "overwrite", "targetExpectedHash": result.AfterHash,
	})
	assertDisk(t, dir, "copy/file.txt", "changed\r\n")
	writeFixture(t, dir, "binary.dat", "a\x00b")
	testFailure(t, tool, "copy", map[string]any{"sourcePath": "binary.dat", "targetPath": "copy.dat"}, "UNSUPPORTED_FILE_TYPE", "none")
	binaryInfo := testCall[statResult](t, tool, "stat", map[string]any{"filePath": "binary.dat", "includeHash": true})
	if binaryInfo.ContentHash == nil || *binaryInfo.ContentHash != digest([]byte("a\x00b")) {
		t.Fatal(binaryInfo)
	}
	testCall[pathMutationResult](t, tool, "remove", map[string]any{"path": "binary.dat", "expectedHash": binaryInfo.ContentHash})
}

func assertFailureReceipt(t *testing.T, failed *ToolError, effect string, committed bool) {
	t.Helper()
	if failed == nil {
		t.Fatal("expected an error with a mutation receipt")
	}
	var response struct {
		Effect string `json:"effect"`
		Data   *struct {
			Effect    string `json:"effect"`
			Committed bool   `json:"committed"`
		} `json:"data"`
	}
	if err := json.Unmarshal([]byte(failed.Error()), &response); err != nil {
		t.Fatal(err)
	}
	if response.Data == nil || response.Effect != effect || response.Data.Effect != effect || response.Data.Committed != committed {
		t.Fatalf("inconsistent mutation receipt: %s", failed.Error())
	}
}

func TestFailedMutationReceiptsAgree(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "source")
	writeFixture(t, dir, "target.txt", "unchanged")
	copied := testFailure(t, tool, "copy", map[string]any{
		"sourcePath": "source.txt", "targetPath": "target.txt",
	}, "FILE_EXISTS", "none")
	assertFailureReceipt(t, copied, "none", false)
	assertDisk(t, dir, "target.txt", "unchanged")
	created := testFailure(t, tool, "mkdir", map[string]any{
		"path": "missing/child", "parents": false,
	}, "FILE_NOT_FOUND", "none")
	assertFailureReceipt(t, created, "none", false)
	if _, err := os.Stat(filepath.Join(dir, "missing")); !os.IsNotExist(err) {
		t.Fatalf("failed mkdir changed the directory tree: %v", err)
	}
}

type cancelAfterDirectoryContext struct {
	context.Context
	path string
}

func (c cancelAfterDirectoryContext) Err() error {
	if _, err := os.Stat(c.path); err == nil {
		return context.Canceled
	}
	return c.Context.Err()
}

func TestPartialMutationReceiptsAgree(t *testing.T) {
	for _, action := range []string{"mkdir", "copy"} {
		t.Run(action, func(t *testing.T) {
			tool, dir := testTool(t)
			writeFixture(t, dir, "source.txt", "source")
			root, err := os.OpenRoot(dir)
			if err != nil {
				t.Fatal(err)
			}
			defer root.Close()
			ctx := cancelAfterDirectoryContext{Context: context.Background(), path: filepath.Join(dir, "created")}
			var failed *ToolError
			switch action {
			case "mkdir":
				_, failed = tool.mkdir(ctx, root, `{"path":"created/deep"}`)
			case "copy":
				_, failed = tool.copy(ctx, root, `{"sourcePath":"source.txt","targetPath":"created/deep/copy.txt"}`)
			}
			assertFailureReceipt(t, failed, "partial", false)
			if failed.Code != "CANCELLED" {
				t.Fatalf("unexpected failure: %v", failed)
			}
			if info, err := os.Stat(filepath.Join(dir, "created")); err != nil || !info.IsDir() {
				t.Fatalf("expected the reported parent directory: %v", err)
			}
			if _, err := os.Stat(filepath.Join(dir, "created/deep")); !os.IsNotExist(err) {
				t.Fatalf("mutation continued after cancellation: %v", err)
			}
		})
	}
}
