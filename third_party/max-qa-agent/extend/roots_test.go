package extend

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func testReadOnlyTool(t *testing.T) (*FileTool, string, string, string) {
	t.Helper()
	parent := t.TempDir()
	workdir, first, second := filepath.Join(parent, "work"), filepath.Join(parent, "reference"), filepath.Join(parent, "other")
	for _, directory := range []string{workdir, first, second} {
		if err := os.Mkdir(directory, 0755); err != nil {
			t.Fatal(err)
		}
	}
	tool, err := NewFileTool(workdir, first, second)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(tool.Close)
	return tool, tool.workdir, tool.readOnly[0].workdir, tool.readOnly[1].workdir
}

func TestReadOnlyRootConfiguration(t *testing.T) {
	parent := t.TempDir()
	work, extra := filepath.Join(parent, "work"), filepath.Join(parent, "extra")
	for _, directory := range []string{work, extra, filepath.Join(work, "nested")} {
		if err := os.MkdirAll(directory, 0755); err != nil {
			t.Fatal(err)
		}
	}
	writeFixture(t, parent, "plain.txt", "text")
	for _, sample := range []struct {
		name, path, code string
	}{
		{"empty", "", "INVALID_ARGUMENTS"},
		{"missing", filepath.Join(parent, "missing"), "FILE_NOT_FOUND"},
		{"file", filepath.Join(parent, "plain.txt"), "NOT_A_DIRECTORY"},
		{"same", work, "INVALID_ARGUMENTS"},
		{"inside_workdir", filepath.Join(work, "nested"), "INVALID_ARGUMENTS"},
	} {
		t.Run(sample.name, func(t *testing.T) {
			tool, err := NewFileTool(work, sample.path)
			if tool != nil {
				tool.Close()
				t.Fatal("invalid configuration produced a usable tool")
			}
			var failed *ToolError
			if !errors.As(err, &failed) || failed.Code != sample.code {
				t.Fatalf("expected %s, got %v", sample.code, err)
			}
		})
	}
	alias := filepath.Join(parent, "alias")
	if err := os.Symlink(extra, alias); err != nil {
		t.Fatal(err)
	}
	tool, err := NewFileTool(work, alias)
	if err != nil {
		t.Fatal(err)
	}
	defer tool.Close()
	writeFixture(t, extra, "text.txt", "reference")
	for _, root := range []string{alias, tool.readOnly[0].workdir} {
		page := testCall[textPage](t, tool, "read", map[string]any{"filePath": filepath.Join(root, "text.txt")})
		if page.Content != "reference" || page.Path != filepath.ToSlash(filepath.Join(tool.readOnly[0].workdir, "text.txt")) {
			t.Fatal(page)
		}
	}
	plain, err := NewFileTool(work)
	if err != nil {
		t.Fatal(err)
	}
	defer plain.Close()
	testFailure(t, plain, "read", map[string]any{"filePath": filepath.Join(extra, "text.txt")}, "PATH_OUTSIDE_WORKDIR", "none")
}

func TestReadOnlyQueriesAndDefaultScope(t *testing.T) {
	tool, work, extra, other := testReadOnlyTool(t)
	content := "\ufefffirst\r\nneedle\r\nlast\r\n"
	writeFixture(t, work, "local.txt", "local needle\n")
	writeFixture(t, extra, "text.txt", content)
	writeFixture(t, extra, "nested/child.txt", "child needle\n")
	writeFixture(t, other, "text.txt", "other needle\n")
	path := filepath.Join(extra, "text.txt")
	first := testCall[textPage](t, tool, "read", map[string]any{"filePath": path, "limit": 1})
	if first.Path != filepath.ToSlash(path) || first.Content != "first\r\n" || !first.BOMSkipped ||
		first.ContentHash == nil || *first.ContentHash != digest([]byte(content)) || first.NextCursor == nil {
		t.Fatal(first)
	}
	next := testCall[textPage](t, tool, "read", map[string]any{"filePath": first.Path, "cursor": first.NextCursor})
	if next.Content != "needle\r\nlast\r\n" || next.Path != first.Path || !next.Complete {
		t.Fatal(next)
	}
	tail := testCall[textPage](t, tool, "read", map[string]any{"filePath": path, "tail": 1})
	if tail.Content != "last\r\n" || tail.StartLine != 3 {
		t.Fatal(tail)
	}
	info := testCall[statResult](t, tool, "stat", map[string]any{"filePath": path, "includeHash": true})
	if info.Path != first.Path || info.ContentHash == nil || *info.ContentHash != *first.ContentHash || info.Size != int64(len(content)) {
		t.Fatal(info)
	}
	dir := testCall[directoryPage](t, tool, "read", map[string]any{"filePath": extra, "limit": 1})
	if dir.Path != filepath.ToSlash(extra) || dir.NextCursor == nil || len(dir.Entries) != 1 || dir.Entries[0].Name != "nested" {
		t.Fatal(dir)
	}
	dirNext := testCall[directoryPage](t, tool, "read", map[string]any{"filePath": extra, "cursor": dir.NextCursor})
	if len(dirNext.Entries) != 1 || dirNext.Entries[0].Name != "text.txt" || !dirNext.Complete {
		t.Fatal(dirNext)
	}
	files := testCall[globResult](t, tool, "glob", map[string]any{"path": extra, "pattern": "**/*.txt"})
	if files.Count != 2 || !files.Complete {
		t.Fatal(files)
	}
	for _, path := range files.Paths {
		if !filepath.IsAbs(path) {
			t.Fatalf("external glob returned ambiguous relative path: %q", path)
		}
		testCall[statResult](t, tool, "stat", map[string]any{"filePath": path})
	}
	found := testCall[grepResult](t, tool, "grep", map[string]any{
		"path": extra, "pattern": "needle", "include": "*.txt", "beforeContext": 1, "afterContext": 1,
	})
	if found.Count != 1 || found.FilteredFiles != 1 || found.Matches[0].Path != filepath.ToSlash(path) ||
		len(found.Matches[0].Before) != 1 || len(found.Matches[0].After) != 1 {
		t.Fatal(found)
	}
	single := testCall[grepResult](t, tool, "grep", map[string]any{"path": filepath.Join(other, "text.txt"), "pattern": "other", "include": "*.txt"})
	if single.Count != 1 || single.Matches[0].Path != filepath.ToSlash(filepath.Join(other, "text.txt")) {
		t.Fatal(single)
	}
	local := testCall[globResult](t, tool, "glob", map[string]any{"pattern": "**/*"})
	if local.Count != 1 || local.Paths[0] != "local.txt" {
		t.Fatal(local)
	}
	localSearch := testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "needle"})
	if localSearch.Count != 1 || localSearch.Matches[0].Path != "local.txt" {
		t.Fatal(localSearch)
	}
	testFailure(t, tool, "read", map[string]any{"filePath": "text.txt"}, "FILE_NOT_FOUND", "none")
}

func TestReadOnlyWritesAreRejectedBeforeEffects(t *testing.T) {
	tool, work, extra, _ := testReadOnlyTool(t)
	writeFixture(t, extra, "text.txt", "reference\n")
	writeFixture(t, work, "local.txt", "local\n")
	path := filepath.Join(extra, "text.txt")
	hash := digest([]byte("reference\n"))
	for _, sample := range []struct {
		name, action string
		args         any
	}{
		{"create", "write", map[string]any{"filePath": filepath.Join(extra, "new.txt"), "content": "bad"}},
		{"overwrite", "write", map[string]any{"filePath": path, "content": "bad", "mode": "overwrite", "expectedHash": hash}},
		{"append", "write", map[string]any{"filePath": path, "content": "bad", "mode": "append", "expectedHash": hash}},
		{"edit", "edit", map[string]any{"filePath": path, "oldString": "reference", "newString": "bad"}},
		{"mkdir", "mkdir", map[string]any{"path": filepath.Join(extra, "new/deep")}},
		{"remove_file", "remove", map[string]any{"path": path, "expectedHash": hash}},
		{"remove_root", "remove", map[string]any{"path": extra}},
		{"copy_target", "copy", map[string]any{"sourcePath": "local.txt", "targetPath": filepath.Join(extra, "copy.txt")}},
		{"patch_add", "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Add File: " + filepath.Join(extra, "added.txt") + "\n+bad\n*** End Patch"}},
		{"patch_update", "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Update File: " + path + "\n@@\n-reference\n+bad\n*** End Patch"}},
		{"patch_delete", "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Delete File: " + path + "\n*** End Patch"}},
		{"patch_move_source", "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Update File: " + path + "\n*** Move to: moved.txt\n*** End Patch"}},
		{"patch_move_target", "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Update File: local.txt\n*** Move to: " + filepath.Join(extra, "moved.txt") + "\n*** End Patch"}},
		{"patch_preflight", "apply_patch", map[string]any{"patchText": "*** Begin Patch\n*** Add File: before.txt\n+before\n*** Delete File: " + path + "\n*** End Patch"}},
	} {
		t.Run(sample.name, func(t *testing.T) {
			testFailure(t, tool, sample.action, sample.args, "READ_ONLY_PATH", "none")
			assertDisk(t, extra, "text.txt", "reference\n")
			assertDisk(t, work, "local.txt", "local\n")
			entries, err := os.ReadDir(extra)
			if err != nil || len(entries) != 1 {
				t.Fatalf("read-only directory changed: %v %v", entries, err)
			}
			if _, err := os.Stat(filepath.Join(work, "before.txt")); !os.IsNotExist(err) {
				t.Fatal("patch committed before rejecting read-only target")
			}
		})
	}
	testCall[mutationResult](t, tool, "write", map[string]any{"filePath": "allowed.txt", "content": "allowed"})
}

func TestReadOnlyCopySourceAndTargetHashes(t *testing.T) {
	tool, work, extra, _ := testReadOnlyTool(t)
	content := "\ufeffsource\r\n"
	writeFixture(t, extra, "same.txt", content)
	source := filepath.Join(extra, "same.txt")
	result := testCall[mutationResult](t, tool, "copy", map[string]any{
		"sourcePath": source, "targetPath": "same.txt", "expectedHash": digest([]byte(content)),
	})
	if result.Path != "same.txt" || result.AfterHash != digest([]byte(content)) || !result.Committed {
		t.Fatal(result)
	}
	assertDisk(t, work, "same.txt", content)
	assertDisk(t, extra, "same.txt", content)
	testFailure(t, tool, "copy", map[string]any{
		"sourcePath": source, "targetPath": "bad.txt", "expectedHash": strings.Repeat("0", 64),
	}, "FILE_CHANGED", "none")
	testFailure(t, tool, "copy", map[string]any{
		"sourcePath": source, "targetPath": "same.txt", "mode": "overwrite", "targetExpectedHash": strings.Repeat("0", 64),
	}, "FILE_CHANGED", "none")
	writeFixture(t, work, "same.txt", "old")
	testCall[mutationResult](t, tool, "copy", map[string]any{
		"sourcePath": source, "targetPath": filepath.Join(work, "same.txt"), "mode": "overwrite", "targetExpectedHash": digest([]byte("old")),
	})
	assertDisk(t, work, "same.txt", content)
	assertDisk(t, extra, "same.txt", content)
}

func TestReadOnlyCursorIsBoundToRoot(t *testing.T) {
	tool, work, extra, other := testReadOnlyTool(t)
	for _, directory := range []string{work, extra, other} {
		writeFixture(t, directory, "same.txt", "a\nb\n")
		writeFixture(t, directory, "dir/a.txt", "a")
		writeFixture(t, directory, "dir/b.txt", "b")
	}
	first := testCall[textPage](t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "same.txt"), "limit": 1})
	for _, path := range []string{"same.txt", filepath.Join(other, "same.txt")} {
		testFailure(t, tool, "read", map[string]any{"filePath": path, "cursor": first.NextCursor}, "INVALID_CURSOR", "none")
	}
	dir := testCall[directoryPage](t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "dir"), "limit": 1})
	testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(other, "dir"), "cursor": dir.NextCursor}, "INVALID_CURSOR", "none")
	writeFixture(t, extra, "same.txt", "changed\nb\n")
	testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "same.txt"), "cursor": first.NextCursor}, "FILE_CHANGED", "none")
}

func TestReadOnlyAliasesAndInvalidInputs(t *testing.T) {
	tool, _, extra, _ := testReadOnlyTool(t)
	writeFixture(t, extra, "lower.txt", "reference")
	if _, err := os.Lstat(filepath.Join(extra, "LOWER.TXT")); err == nil {
		failed := testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "LOWER.TXT")}, "PATH_CASE_MISMATCH", "none")
		paths, ok := failed.Data.(map[string]string)
		if !ok || paths["actualPath"] != filepath.ToSlash(filepath.Join(extra, "lower.txt")) {
			t.Fatalf("case diagnostic did not return a usable absolute path: %+v", failed.Data)
		}
		testCall[textPage](t, tool, "read", map[string]any{"filePath": paths["actualPath"]})
	}
	for _, path := range []string{"", extra + "/bad\x00"} {
		testFailure(t, tool, "read", map[string]any{"filePath": path}, "INVALID_ARGUMENTS", "none")
	}
	testFailure(t, tool, "read", "{\"filePath\":\"\xff\"}", "INVALID_ARGUMENTS", "none")
	testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "missing.txt")}, "FILE_NOT_FOUND", "none")
}

func TestReadOnlyRootReplacementAndPathEscape(t *testing.T) {
	tool, _, extra, _ := testReadOnlyTool(t)
	sibling := extra + "-not-allowed"
	if err := os.Mkdir(sibling, 0755); err != nil {
		t.Fatal(err)
	}
	writeFixture(t, sibling, "text.txt", "outside")
	for _, path := range []string{filepath.Join(sibling, "text.txt"), extra + "/../reference-not-allowed/text.txt", "../reference/text.txt"} {
		testFailure(t, tool, "read", map[string]any{"filePath": path}, "PATH_OUTSIDE_WORKDIR", "none")
	}
	writeFixture(t, extra, "text.txt", "original")
	if err := os.Rename(extra, extra+"-original"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(extra, 0755); err != nil {
		t.Fatal(err)
	}
	writeFixture(t, extra, "text.txt", "replacement")
	for _, sample := range []struct {
		action string
		args   any
	}{
		{"read", map[string]any{"filePath": filepath.Join(extra, "text.txt")}},
		{"stat", map[string]any{"filePath": filepath.Join(extra, "text.txt")}},
		{"glob", map[string]any{"path": extra, "pattern": "**/*"}},
		{"grep", map[string]any{"path": extra, "pattern": "."}},
		{"copy", map[string]any{"sourcePath": filepath.Join(extra, "text.txt"), "targetPath": "copied.txt"}},
	} {
		testFailure(t, tool, sample.action, sample.args, "READ_ONLY_ROOT_CHANGED", "none")
	}
	assertDisk(t, extra, "text.txt", "replacement")
	assertDisk(t, extra+"-original", "text.txt", "original")
}

func TestReadOnlyUnlistedRootsAreRejected(t *testing.T) {
	tool, _, _, _ := testReadOnlyTool(t)
	outside := t.TempDir()
	writeFixture(t, outside, "text.txt", "unlisted")
	for _, sample := range []struct {
		action string
		args   any
	}{
		{"read", map[string]any{"filePath": filepath.Join(outside, "text.txt")}},
		{"stat", map[string]any{"filePath": filepath.Join(outside, "text.txt")}},
		{"glob", map[string]any{"path": outside, "pattern": "**/*"}},
		{"grep", map[string]any{"path": outside, "pattern": "."}},
		{"copy", map[string]any{"sourcePath": filepath.Join(outside, "text.txt"), "targetPath": "copied.txt"}},
	} {
		testFailure(t, tool, sample.action, sample.args, "PATH_OUTSIDE_WORKDIR", "none")
	}
	assertDisk(t, outside, "text.txt", "unlisted")
}

func TestReadOnlyLinksRemainRootBounded(t *testing.T) {
	tool, work, extra, other := testReadOnlyTool(t)
	writeFixture(t, extra, "text.txt", "inside")
	writeFixture(t, other, "text.txt", "other")
	for _, link := range []struct{ path, target string }{
		{filepath.Join(extra, "inside.txt"), "text.txt"},
		{filepath.Join(extra, "outside.txt"), "../other/text.txt"},
		{filepath.Join(work, "external.txt"), filepath.Join(extra, "text.txt")},
	} {
		if err := os.Symlink(link.target, link.path); err != nil {
			t.Fatal(err)
		}
	}
	inside := testCall[textPage](t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "inside.txt")})
	if inside.Content != "inside" {
		t.Fatal(inside)
	}
	for _, path := range []string{filepath.Join(extra, "outside.txt"), "external.txt"} {
		if _, err := tool.Execute("read", "", testArguments(t, map[string]any{"filePath": path}), time.Second); err == nil {
			t.Fatalf("followed a link outside the selected root: %s", path)
		}
	}
	testFailure(t, tool, "copy", map[string]any{"sourcePath": filepath.Join(extra, "inside.txt"), "targetPath": "copy.txt"}, "SYMLINK_NOT_ALLOWED", "none")
	testFailure(t, tool, "grep", map[string]any{"path": filepath.Join(extra, "inside.txt"), "pattern": "."}, "SYMLINK_NOT_ALLOWED", "none")
	found := testCall[globResult](t, tool, "glob", map[string]any{"path": extra, "pattern": "**/*"})
	if found.Count != 1 || found.SkippedLinks != 2 {
		t.Fatal(found)
	}
}

func TestReadOnlyOverlappingRootsAndWorkdirPrecedence(t *testing.T) {
	parent := t.TempDir()
	work := filepath.Join(parent, "work")
	nested := filepath.Join(parent, "nested")
	for _, directory := range []string{work, nested} {
		if err := os.Mkdir(directory, 0755); err != nil {
			t.Fatal(err)
		}
	}
	tool, err := NewFileTool(work, parent, nested)
	if err != nil {
		t.Fatal(err)
	}
	defer tool.Close()
	writeFixture(t, nested, "text.txt", "reference")
	writeFixture(t, work, "text.txt", "local")
	canonicalParent := filepath.Dir(tool.workdir)
	page := testCall[textPage](t, tool, "read", map[string]any{"filePath": filepath.Join(work, "text.txt")})
	if page.Path != "text.txt" || page.Content != "local" {
		t.Fatal(page)
	}
	testCall[mutationResult](t, tool, "write", map[string]any{"filePath": filepath.Join(work, "new.txt"), "content": "allowed"})
	root, err := os.OpenRoot(tool.workdir)
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	access, failed := tool.openReadAccess(context.Background(), root, filepath.Join(nested, "text.txt"))
	if failed != nil {
		t.Fatal(failed)
	}
	if access.root.Name() != filepath.Join(canonicalParent, "nested") {
		t.Fatal("did not select the most specific read-only root")
	}
	if failed := access.finish(nil, nil, false); failed != nil {
		t.Fatal(failed)
	}
	testFailure(t, tool, "remove", map[string]any{"path": filepath.Join(nested, "text.txt"), "expectedHash": digest([]byte("reference"))}, "READ_ONLY_PATH", "none")
	if err := os.Rename(nested, nested+"-original"); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(nested, 0755); err != nil {
		t.Fatal(err)
	}
	writeFixture(t, nested, "text.txt", "replacement")
	testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(nested, "text.txt")}, "READ_ONLY_ROOT_CHANGED", "none")
}

func TestReadOnlyPaginationBudgetAndSearchIssues(t *testing.T) {
	tool, _, extra, _ := testReadOnlyTool(t)
	content := "\ufeff" + strings.Repeat("\u4e2d\"\\", 2000) + "\r\nend"
	writeFixture(t, extra, "long.txt", content)
	args := map[string]any{"filePath": filepath.Join(extra, "long.txt")}
	var joined strings.Builder
	for range 20 {
		output, err := tool.Execute("read", "", testArguments(t, args), 30*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		if len(output) > maxPageBytes {
			t.Fatalf("external read exceeds page budget: %d", len(output))
		}
		var page textPage
		if err := json.Unmarshal([]byte(output), &page); err != nil {
			t.Fatal(err)
		}
		joined.WriteString(page.Content)
		if page.Complete {
			break
		}
		if page.NextCursor == nil {
			t.Fatal("missing continuation")
		}
		args = map[string]any{"filePath": page.Path, "cursor": page.NextCursor}
	}
	if joined.String() != strings.TrimPrefix(content, "\ufeff") {
		t.Fatal("external pagination changed text")
	}
	writeFixture(t, extra, "invalid.txt", "hit\n\xff")
	found := testCall[grepResult](t, tool, "grep", map[string]any{"path": filepath.Join(extra, "invalid.txt"), "pattern": "hit"})
	if found.Complete || found.Count != 0 || len(found.Issues) != 1 || found.Issues[0].Path != filepath.ToSlash(filepath.Join(extra, "invalid.txt")) {
		t.Fatal(found)
	}
	if err := os.Mkdir(filepath.Join(extra, "search"), 0755); err != nil {
		t.Fatal(err)
	}
	for i := range 12 {
		writeFixture(t, extra, filepath.Join("search", strings.Repeat("x", 100)+string(rune('a'+i))+".txt"), strings.Repeat("hit\n", 200))
	}
	output, err := tool.Execute("grep", "", testArguments(t, map[string]any{
		"path": filepath.Join(extra, "search"), "pattern": "hit", "limit": 1000, "beforeContext": 20, "afterContext": 20,
	}), 30*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if len(output) > 1024*1024 {
		t.Fatalf("external search exceeds output budget: %d", len(output))
	}
	var bounded grepResult
	if err := json.Unmarshal([]byte(output), &bounded); err != nil {
		t.Fatal(err)
	}
	if bounded.Complete || bounded.StopReason != "result_limit" || bounded.Count == 0 {
		t.Fatalf("external search did not report budget exhaustion: %+v", bounded)
	}
}

func TestReadOnlySchemaAndConcurrentAccess(t *testing.T) {
	tool, _, extra, _ := testReadOnlyTool(t)
	writeFixture(t, extra, "text.txt", "reference\n")
	descriptors, err := tool.Functions()
	if err != nil {
		t.Fatal(err)
	}
	for _, descriptor := range descriptors {
		schema := descriptor.InputSchema.(map[string]any)
		properties := schema["properties"].(map[string]any)
		readField := ""
		switch descriptor.Name {
		case "read", "stat":
			readField = "filePath"
		case "glob", "grep":
			readField = "path"
		case "copy":
			readField = "sourcePath"
		}
		if readField != "" {
			description := properties[readField].(map[string]any)["description"].(string)
			if !strings.Contains(description, extra) || !strings.Contains(description, "Relative paths resolve ONLY inside workdir") {
				t.Fatalf("%s does not describe the allowlist", descriptor.Name)
			}
		}
		if descriptor.Name == "copy" {
			target := properties["targetPath"].(map[string]any)["description"].(string)
			if !strings.Contains(target, "No access outside workdir") || strings.Contains(target, extra) {
				t.Fatal("copy target schema incorrectly allows external writes")
			}
		}
	}
	var wg sync.WaitGroup
	for range 8 {
		wg.Go(func() {
			for _, action := range []string{"read", "stat", "glob", "grep"} {
				var args any
				switch action {
				case "read", "stat":
					args = map[string]any{"filePath": filepath.Join(extra, "text.txt")}
				case "glob":
					args = map[string]any{"path": extra, "pattern": "**/*"}
				case "grep":
					args = map[string]any{"path": extra, "pattern": "."}
				}
				if _, err := tool.Execute(action, "", testArguments(t, args), 30*time.Second); err != nil {
					t.Errorf("concurrent %s: %v", action, err)
				}
			}
		})
	}
	wg.Wait()
	tool.Close()
	testFailure(t, tool, "read", map[string]any{"filePath": filepath.Join(extra, "text.txt")}, "TOOL_CLOSED", "none")
}
