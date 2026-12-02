package extend

import (
	"encoding/json"
	"strings"
	"testing"
	"time"
)

func TestGrepSearchDomainStatistics(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "nested/text.txt", "needle\n")
	filtered := testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "needle", "include": "*.txt"})
	if filtered.Count != 0 || !filtered.Complete || filtered.ScannedFiles != 0 ||
		filtered.CandidateFiles != 1 || filtered.FilteredFiles != 1 || filtered.ScannedBytes != 0 {
		t.Fatal(filtered)
	}
	searched := testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "absent", "include": "**/*.txt"})
	if searched.Count != 0 || !searched.Complete || searched.ScannedFiles != 1 || searched.ScannedBytes != 7 || searched.FilteredFiles != 0 {
		t.Fatal(searched)
	}
	hit := testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "NEEDLE", "include": "**/*.txt", "caseInsensitive": true})
	if hit.Count != 1 || hit.Matches[0].Line != 1 {
		t.Fatal(hit)
	}
	single := testCall[grepResult](t, tool, "grep", map[string]any{"pattern": ".", "path": "nested/text.txt", "include": "other.txt"})
	if single.CandidateFiles != 1 || single.ScannedFiles != 0 || single.Count != 0 {
		t.Fatal(single)
	}
}

func TestGrepContextAndMatchLimits(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "before\nhit\nhit\nbetween\nend\n")
	result := testCall[grepResult](t, tool, "grep", map[string]any{
		"path": "text.txt", "pattern": "hit", "limit": 1, "beforeContext": 1, "afterContext": 2,
	})
	if result.Count != 1 || result.Complete || result.StopReason != "match_limit" {
		t.Fatal(result)
	}
	match := result.Matches[0]
	if match.Line != 2 || len(match.Before) != 1 || match.Before[0].Line != 1 || match.Before[0].Text != "before" ||
		len(match.After) != 2 || match.After[0].Text != "hit" || match.After[1].Text != "between" || match.ContextTruncated {
		t.Fatal(match)
	}
	exact := testCall[grepResult](t, tool, "grep", map[string]any{
		"path": "text.txt", "pattern": "end", "limit": 1, "beforeContext": 2, "afterContext": 2,
	})
	if exact.Count != 1 || !exact.Complete || len(exact.Matches[0].Before) != 2 || len(exact.Matches[0].After) != 0 || exact.Matches[0].ContextTruncated {
		t.Fatal(exact)
	}
	for _, args := range []map[string]any{
		{"pattern": ".", "beforeContext": -1}, {"pattern": ".", "afterContext": 21},
	} {
		testFailure(t, tool, "grep", args, "INVALID_ARGUMENTS", "none")
	}
}

func TestGrepContextBudgetsAndInvalidFile(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "big.txt", strings.Repeat(strings.Repeat("\"", 3000)+"\n", 150))
	output, err := tool.Execute("grep", "", `{"path":"big.txt","pattern":".","limit":1000,"beforeContext":20,"afterContext":20}`, 30*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if len(output) > 1024*1024 {
		t.Fatalf("grep result exceeds 1 MiB: %d", len(output))
	}
	var result grepResult
	if err := json.Unmarshal([]byte(output), &result); err != nil {
		t.Fatal(err)
	}
	if result.Complete || result.StopReason != "result_limit" || len(result.Matches) == 0 || !result.Matches[0].LineTruncated {
		t.Fatalf("bad budget receipt: complete=%v stop=%s count=%d", result.Complete, result.StopReason, result.Count)
	}
	if !result.Matches[len(result.Matches)-1].ContextTruncated {
		t.Fatal("incomplete following context was not marked")
	}
	writeFixture(t, dir, "invalid.txt", "hit\n\xff\n")
	invalid := testCall[grepResult](t, tool, "grep", map[string]any{"path": "invalid.txt", "pattern": "hit", "afterContext": 2})
	if invalid.Complete || invalid.Count != 0 || invalid.IssueCount != 1 {
		t.Fatal(invalid)
	}
}

func TestGlobAndGrepExistingFilters(t *testing.T) {
	tool, dir := testTool(t)
	for _, name := range []string{"root.txt", "nested/a.txt", "nested/b.go", ".hidden.txt", ".git/config"} {
		writeFixture(t, dir, name, "hit hit\n")
	}
	files := testCall[globResult](t, tool, "glob", map[string]any{"pattern": "**/*.{txt,go}"})
	if files.Count != 3 || !files.Complete {
		t.Fatal(files)
	}
	limited := testCall[globResult](t, tool, "glob", map[string]any{"pattern": "**/*", "limit": 1})
	if limited.Count != 1 || limited.Complete || limited.StopReason != "match_limit" {
		t.Fatal(limited)
	}
	hidden := testCall[grepResult](t, tool, "grep", map[string]any{"pattern": "hit", "includeHidden": true})
	if hidden.Count != 4 || !hidden.Complete {
		t.Fatal(hidden)
	}
	testFailure(t, tool, "glob", map[string]any{"pattern": "***.txt"}, "INVALID_GLOB", "none")
	testFailure(t, tool, "grep", map[string]any{"pattern": "(?<=x)y"}, "INVALID_PATTERN", "none")
}
