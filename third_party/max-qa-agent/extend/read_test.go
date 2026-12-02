package extend

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
	"unicode/utf8"
)

func TestReadPaginationIsLossless(t *testing.T) {
	tool, dir := testTool(t)
	content := "\ufeff" + strings.Repeat("\u4e2d\"\\", 20000) + "\r\nsecond\r\nlast"
	writeFixture(t, dir, "long.txt", content)
	args := map[string]any{"filePath": "long.txt", "limit": 1}
	var joined strings.Builder
	pages := 0
	for {
		output, err := tool.Execute("read", "", testArguments(t, args), 30*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		if len(output) > maxPageBytes {
			t.Fatalf("page has %d bytes; maximum %d", len(output), maxPageBytes)
		}
		var page textPage
		if err := json.Unmarshal([]byte(output), &page); err != nil {
			t.Fatal(err)
		}
		if page.ContentHash == nil || *page.ContentHash != digest([]byte(content)) ||
			page.HashState != "verified" || page.ContentHashScope != "file" ||
			page.FileBytes != int64(len(content)) || !page.BOMSkipped ||
			page.ReturnedBytes != len(page.Content) || !utf8.ValidString(page.Content) {
			t.Fatalf("invalid page metadata: %+v", page)
		}
		if pages > 0 && joined.Len() < len(content)-3-len("\r\nsecond\r\nlast") && !page.StartsMidLine {
			t.Fatal("long-line continuation lost startsMidLine")
		}
		joined.WriteString(page.Content)
		pages++
		if page.Complete {
			if page.NextCursor != nil {
				t.Fatal("EOF page has a cursor")
			}
			break
		}
		if page.NextCursor == nil || pages > 100 {
			t.Fatal("pagination did not make progress")
		}
		args = map[string]any{"filePath": "long.txt", "limit": 1, "cursor": *page.NextCursor}
	}
	if joined.String() != strings.TrimPrefix(content, "\ufeff") || pages < 3 {
		t.Fatal("pagination changed the file content")
	}
}

func TestReadTail(t *testing.T) {
	for _, sample := range []struct {
		name, content, want string
		tail, start         int
	}{
		{"empty", "", "", 2, 1},
		{"bom_only", "\ufeff", "", 1, 1},
		{"one", "a", "a", 1, 1},
		{"terminated", "a\nb\nc\n", "b\nc\n", 2, 2},
		{"unterminated", "a\nb\nc", "b\nc", 2, 2},
		{"blank_tail", "a\n\n", "\n", 1, 2},
		{"all_blank", "\n\n", "\n", 1, 2},
		{"crlf_bom", "\ufeffa\r\nb\r\nc\r\n", "b\r\nc\r\n", 2, 2},
		{"all", "a\nb\n", "a\nb\n", 20, 1},
	} {
		t.Run(sample.name, func(t *testing.T) {
			tool, dir := testTool(t)
			writeFixture(t, dir, "text.txt", sample.content)
			page := testCall[textPage](t, tool, "read", map[string]any{"filePath": "text.txt", "tail": sample.tail})
			if page.Content != sample.want || page.StartLine != sample.start || !page.Complete {
				t.Fatalf("got %+v; want content=%q start=%d", page, sample.want, sample.start)
			}
		})
	}
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "a\nb\nc\n")
	first := testCall[textPage](t, tool, "read", map[string]any{"filePath": "text.txt", "tail": 2, "limit": 1})
	if first.Content != "b\n" || first.NextCursor == nil {
		t.Fatal(first)
	}
	next := testCall[textPage](t, tool, "read", map[string]any{"filePath": "text.txt", "cursor": first.NextCursor})
	if next.Content != "c\n" {
		t.Fatal(next)
	}
	for _, args := range []map[string]any{
		{"filePath": "text.txt", "tail": 0}, {"filePath": "text.txt", "tail": 2001},
		{"filePath": "text.txt", "tail": 1, "offset": 1},
		{"filePath": "text.txt", "tail": 1, "cursor": first.NextCursor},
		{"filePath": ".", "tail": 1},
	} {
		testFailure(t, tool, "read", args, "INVALID_ARGUMENTS", "none")
	}
	if _, _, failed := tailPosition(context.Background(), strings.NewReader(""), 0, 64*1024*1024+1, 1); failed == nil || failed.Code != "READ_SCAN_LIMIT" {
		t.Fatalf("tail must enforce its scan budget: %v", failed)
	}
}

func TestReadCursorIdentityAndOffsets(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "a\nb\n")
	writeFixture(t, dir, "other.txt", "a\nb\n")
	first := testCall[textPage](t, tool, "read", map[string]any{"filePath": "text.txt", "limit": 1})
	testFailure(t, tool, "read", map[string]any{"filePath": "other.txt", "cursor": first.NextCursor}, "INVALID_CURSOR", "none")
	testFailure(t, tool, "read", map[string]any{"filePath": "text.txt", "offset": 3}, "OFFSET_OUT_OF_RANGE", "none")
	writeFixture(t, dir, "text.txt", "changed\nb\n")
	testFailure(t, tool, "read", map[string]any{"filePath": "text.txt", "cursor": first.NextCursor}, "FILE_CHANGED", "none")
	second, err := NewFileTool(dir)
	if err != nil {
		t.Fatal(err)
	}
	defer second.Close()
	testFailure(t, second, "read", map[string]any{"filePath": "other.txt", "cursor": first.NextCursor}, "CURSOR_EXPIRED", "none")
}

func TestReadDirectoryMetadataAndSnapshot(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "a.txt", "abc")
	writeFixture(t, dir, "b.txt", "b")
	first := testCall[directoryPage](t, tool, "read", map[string]any{"filePath": ".", "limit": 1})
	if len(first.Entries) != 1 || first.Entries[0].Name != "a.txt" || first.Entries[0].Size != 3 ||
		first.Entries[0].Mode != "0644" || first.Entries[0].ModifiedAt == "" || first.NextCursor == nil {
		t.Fatal(first)
	}
	writeFixture(t, dir, "aa.txt", "new")
	next := testCall[directoryPage](t, tool, "read", map[string]any{"filePath": ".", "cursor": first.NextCursor})
	if len(next.Entries) != 1 || next.Entries[0].Name != "b.txt" || !next.Complete {
		t.Fatal(next)
	}
}

func TestReadLargeFileHashAndEncoding(t *testing.T) {
	tool, dir := testTool(t)
	content := strings.Repeat("a", maxFileBytes+1)
	writeFixture(t, dir, "large.txt", content)
	page := testCall[textPage](t, tool, "read", map[string]any{"filePath": "large.txt", "limit": 1})
	if page.ContentHash != nil || page.HashState != "notComputed" || !page.EndsMidLine || len(page.Content) != 2000 {
		t.Fatal(page)
	}
	if err := os.WriteFile(filepath.Join(dir, "invalid.txt"), []byte{'a', '\n', 0xff}, 0644); err != nil {
		t.Fatal(err)
	}
	testFailure(t, tool, "read", map[string]any{"filePath": "invalid.txt", "limit": 1}, "INVALID_ENCODING", "none")
	testFailure(t, tool, "read", map[string]any{"filePath": "large.txt", "offset": 2}, "OFFSET_OUT_OF_RANGE", "none")
}
