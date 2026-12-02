package extend

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

type editArguments struct {
	FilePath     string  `json:"filePath"`
	OldString    string  `json:"oldString"`
	NewString    string  `json:"newString"`
	ReplaceAll   bool    `json:"replaceAll"`
	MatchMode    string  `json:"matchMode"`
	ExpectedHash *string `json:"expectedHash"`
}

type textSpan struct{ start, end int }

type newlineView struct {
	text string
	crs  []int
}

func normalizedView(text string) newlineView {
	var out strings.Builder
	out.Grow(len(text))
	var crs []int
	for i := 0; i < len(text); i++ {
		if text[i] == '\r' && i+1 < len(text) && text[i+1] == '\n' {
			crs = append(crs, out.Len())
			continue
		}
		out.WriteByte(text[i])
	}
	return newlineView{text: out.String(), crs: crs}
}

func (v newlineView) originalOffset(index int) int {
	return index + sort.SearchInts(v.crs, index)
}

func lineEnding(text string) string {
	for i := 0; i < len(text); i++ {
		if text[i] == '\n' {
			if i > 0 && text[i-1] == '\r' {
				return "\r\n"
			}
			return "\n"
		}
	}
	return ""
}

func (t *FileTool) edit(ctx context.Context, root *os.Root, arguments string) (any, *ToolError) {
	args := editArguments{MatchMode: "exact"}
	if failed := decodeArguments(arguments, &args,
		[]string{"filePath", "oldString", "newString", "replaceAll", "matchMode", "expectedHash"},
		[]string{"filePath", "oldString", "newString"}, maxArguments); failed != nil {
		return nil, failed
	}
	if args.OldString == "" {
		return nil, failure("INVALID_ARGUMENTS", "oldString must be non-empty; use write mode=append to append text.")
	}
	if args.OldString == args.NewString {
		return nil, failure("NO_CHANGES", "oldString and newString are identical.")
	}
	if args.MatchMode != "exact" && args.MatchMode != "safe" {
		return nil, failure("INVALID_ARGUMENTS", "matchMode must be exact or safe.")
	}
	if args.ExpectedHash != nil && !validHash(*args.ExpectedHash) {
		return nil, failure("INVALID_ARGUMENTS", "expectedHash must be a lowercase full-file SHA256.")
	}
	name, failed := t.resolve(ctx, root, args.FilePath)
	if failed != nil {
		return nil, failed
	}
	if failed := mutationPath(root, name); failed != nil {
		return nil, failed
	}
	source, failed := readSnapshot(ctx, root, name)
	if failed != nil {
		return nil, failed
	}
	if failed := validateText(source.data); failed != nil {
		return nil, failed
	}
	if failed := validateText([]byte(args.OldString + args.NewString)); failed != nil {
		return nil, failed
	}
	if args.ExpectedHash != nil && source.hash != *args.ExpectedHash {
		return nil, failure("FILE_CHANGED", "expectedHash does not match the existing file.")
	}
	body, sourceBOM := splitBOM(source.data)
	newBody, newBOM := splitBOM([]byte(args.NewString))
	view := normalizedView(string(body))
	old := strings.ReplaceAll(args.OldString, "\r\n", "\n")
	replacement := strings.ReplaceAll(string(newBody), "\r\n", "\n")
	spans, strategy, failed := findReplacement(ctx, view.text, old, args.MatchMode, args.ReplaceAll)
	if failed != nil {
		return nil, failed
	}
	var out strings.Builder
	previous := 0
	for _, span := range spans {
		start, end := view.originalOffset(span.start), view.originalOffset(span.end)
		out.Write(body[previous:start])
		ending := lineEnding(string(body[start:end]))
		if ending == "" {
			ending = lineEnding(string(body))
		}
		if ending == "" {
			ending = "\n"
		}
		out.WriteString(strings.ReplaceAll(replacement, "\n", ending))
		previous = end
		if out.Len() > maxFileBytes {
			return nil, failure("RESOURCE_LIMIT", "Replacement exceeds the 20 MiB file limit.")
		}
	}
	out.Write(body[previous:])
	candidate := withBOM([]byte(out.String()), sourceBOM || newBOM)
	if failed := checkFileSize(candidate); failed != nil {
		return nil, failed
	}
	if bytes.Equal(candidate, source.data) {
		return nil, failure("NO_CHANGES", "Replacement would not change the file bytes.")
	}
	receipt, failed := commitFile(ctx, root, name, candidate, &source)
	result := mutationResult{
		Path: filepath.ToSlash(name), Operation: "edited", Effect: "applied", Bytes: len(candidate),
		BeforeHash: source.hash, AfterHash: digest(candidate), Replacements: len(spans),
		MatchStrategy: strategy, commitReceipt: receipt,
	}
	observeCommit(ctx, root, name, result.BeforeHash, result.AfterHash, receipt)
	if failed != nil {
		result.Effect = failed.Effect
		failed.Data = result
		return nil, failed
	}
	return result, nil
}
