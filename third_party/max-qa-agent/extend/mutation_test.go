package extend

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestWriteBytesAndAppend(t *testing.T) {
	tool, dir := testTool(t)
	for _, sample := range []struct{ name, content string }{
		{"lf.txt", "a\nb\n"}, {"crlf.txt", "a\r\nb\r\n"}, {"cr.txt", "a\rb\n"},
		{"bom.txt", "\ufeffa\r\nb\n"}, {"empty.txt", ""},
	} {
		t.Run(sample.name, func(t *testing.T) {
			result := testCall[mutationResult](t, tool, "write", map[string]any{"filePath": sample.name, "content": sample.content})
			if result.AfterHash != digest([]byte(sample.content)) || result.Bytes != len(sample.content) || !result.Committed {
				t.Fatal(result)
			}
			assertDisk(t, dir, sample.name, sample.content)
			testFailure(t, tool, "write", map[string]any{"filePath": sample.name, "content": "bad"}, "FILE_EXISTS", "none")
			appendix := "\r\n\u4e2d\ufeff"
			appended := testCall[mutationResult](t, tool, "write", map[string]any{
				"filePath": sample.name, "mode": "append", "content": appendix, "expectedHash": result.AfterHash,
			})
			want := sample.content + appendix
			assertDisk(t, dir, sample.name, want)
			if appended.Operation != "appended" || appended.AfterHash != digest([]byte(want)) {
				t.Fatal(appended)
			}
			testFailure(t, tool, "write", map[string]any{
				"filePath": sample.name, "mode": "append", "content": "bad", "expectedHash": result.AfterHash,
			}, "FILE_CHANGED", "none")
			assertDisk(t, dir, sample.name, want)
		})
	}
	for _, args := range []map[string]any{
		{"filePath": "missing.txt", "mode": "append", "content": "x"},
		{"filePath": "lf.txt", "mode": "append", "content": "x", "expectedHash": "bad"},
		{"filePath": "new.txt", "mode": "create", "content": "x", "expectedHash": strings.Repeat("0", 64)},
	} {
		testFailure(t, tool, "write", args, "INVALID_ARGUMENTS", "none")
	}
	testFailure(t, tool, "write", map[string]any{
		"filePath": "missing.txt", "mode": "append", "content": "x", "expectedHash": strings.Repeat("0", 64),
	}, "FILE_NOT_FOUND", "none")
}

func TestOverwritePreservesBOMAndMode(t *testing.T) {
	tool, dir := testTool(t)
	original := "\ufeffold\r\n"
	writeFixture(t, dir, "exec.sh", original)
	if err := os.Chmod(filepath.Join(dir, "exec.sh"), 0755); err != nil {
		t.Fatal(err)
	}
	result := testCall[mutationResult](t, tool, "write", map[string]any{
		"filePath": "exec.sh", "mode": "overwrite", "content": "new\r\n", "expectedHash": digest([]byte(original)),
	})
	assertDisk(t, dir, "exec.sh", "\ufeffnew\r\n")
	info, err := os.Stat(filepath.Join(dir, "exec.sh"))
	if err != nil || info.Mode().Perm() != 0755 || result.AfterHash != digest([]byte("\ufeffnew\r\n")) {
		t.Fatalf("mode or hash not preserved: %v, %v, %+v", info, err, result)
	}
}

func TestSafeWhitespacePreservesLineBoundaries(t *testing.T) {
	for _, sample := range []struct{ name, content, old, replacement, want, strategy string }{
		{"collapse", "ab\ncd\nnext\n", "ab cd", "REPLACED", "", ""},
		{"expand", "ab cd\nnext\n", "ab\ncd", "REPLACED", "", ""},
		{"horizontal", "ab\tcd\nnext\n", "ab cd", "REPLACED", "REPLACED\nnext\n", "whitespaceNormalized"},
		{"unicode_space", "ab\u00a0cd\n", "ab cd", "REPLACED", "REPLACED\n", "whitespaceNormalized"},
		{"multiline", "ab\tcd\n  ef\tgh\n", "ab cd\nef gh", "REPLACED", "REPLACED\n", "whitespaceNormalized"},
		{"indent", "  ab\n  cd\n", "ab\ncd", "REPLACED", "REPLACED\n", "lineTrimmed"},
		{"block_anchor", "head\nvalue=1234\nfoot\n", "head\nvalue=1235\nfoot", "REPLACED", "REPLACED\n", "blockAnchor"},
		{"context", "head\nxxxxxxxx\nkeep\nfoot\n", "head\nyyyyyyyy\nkeep\nfoot", "REPLACED", "REPLACED\n", "contextAware"},
		{"escape", "a\nb\n", `a\nb`, "REPLACED", "REPLACED\n", "escapeNormalized"},
		{"trim_boundary", "prefixabinside", "\nab\n", "REPLACED", "prefixREPLACEDinside", "trimmedBoundary"},
	} {
		t.Run(sample.name, func(t *testing.T) {
			tool, dir := testTool(t)
			writeFixture(t, dir, "source.txt", sample.content)
			args := map[string]any{"filePath": "source.txt", "oldString": sample.old, "newString": sample.replacement, "matchMode": "safe"}
			if sample.want == "" {
				testFailure(t, tool, "edit", args, "TEXT_NOT_FOUND", "none")
				assertDisk(t, dir, "source.txt", sample.content)
			} else {
				result := testCall[mutationResult](t, tool, "edit", args)
				if result.MatchStrategy != sample.strategy {
					t.Fatal(result)
				}
				assertDisk(t, dir, "source.txt", sample.want)
			}
		})
	}
}

func TestEditExistingBehavior(t *testing.T) {
	tool, dir := testTool(t)
	original := "\ufeffa\r\nb\r\n"
	writeFixture(t, dir, "crlf.txt", original)
	page := testCall[textPage](t, tool, "read", map[string]any{"filePath": "crlf.txt"})
	testCall[mutationResult](t, tool, "edit", map[string]any{
		"filePath": "crlf.txt", "oldString": "a\nb", "newString": "A\n$1", "expectedHash": page.ContentHash,
	})
	assertDisk(t, dir, "crlf.txt", "\ufeffA\r\n$1\r\n")
	writeFixture(t, dir, "overlap.txt", "aaa")
	testFailure(t, tool, "edit", map[string]any{
		"filePath": "overlap.txt", "oldString": "aa", "newString": "X",
	}, "AMBIGUOUS_MATCH", "none")
	result := testCall[mutationResult](t, tool, "edit", map[string]any{
		"filePath": "overlap.txt", "oldString": "aa", "newString": "X", "replaceAll": true,
	})
	if result.Replacements != 1 {
		t.Fatal(result)
	}
	assertDisk(t, dir, "overlap.txt", "Xa")
	writeFixture(t, dir, "safe-overlap.txt", "ab\tab\tab")
	testFailure(t, tool, "edit", map[string]any{
		"filePath": "safe-overlap.txt", "oldString": "ab ab", "newString": "X", "matchMode": "safe",
	}, "AMBIGUOUS_MATCH", "none")
	assertDisk(t, dir, "safe-overlap.txt", "ab\tab\tab")
}

func TestAppendSizeLimitAndBinaryRejection(t *testing.T) {
	tool, dir := testTool(t)
	content := strings.Repeat("a", maxFileBytes)
	writeFixture(t, dir, "full.txt", content)
	testFailure(t, tool, "write", map[string]any{
		"filePath": "full.txt", "mode": "append", "content": "x", "expectedHash": digest([]byte(content)),
	}, "RESOURCE_LIMIT", "none")
	info, err := os.Stat(filepath.Join(dir, "full.txt"))
	if err != nil || info.Size() != maxFileBytes {
		t.Fatalf("size changed: %v %v", info, err)
	}
	testFailure(t, tool, "write", map[string]any{"filePath": "binary.txt", "content": "a\x00b"}, "UNSUPPORTED_FILE_TYPE", "none")
}
