package extend

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"unicode/utf8"
)

type grepArguments struct {
	Pattern         string  `json:"pattern"`
	Path            string  `json:"path"`
	Include         *string `json:"include"`
	Limit           int     `json:"limit"`
	CaseInsensitive bool    `json:"caseInsensitive"`
	IncludeHidden   bool    `json:"includeHidden"`
	BeforeContext   int     `json:"beforeContext"`
	AfterContext    int     `json:"afterContext"`
}

type contextLine struct {
	Line          int    `json:"line"`
	Text          string `json:"text"`
	LineTruncated bool   `json:"lineTruncated"`
}

type textMatch struct {
	Path             string        `json:"path"`
	Line             int           `json:"line"`
	Text             string        `json:"text"`
	LineTruncated    bool          `json:"lineTruncated"`
	Before           []contextLine `json:"before,omitempty"`
	After            []contextLine `json:"after,omitempty"`
	ContextTruncated bool          `json:"contextTruncated,omitempty"`
}

type grepResult struct {
	Source         string      `json:"source"`
	Matches        []textMatch `json:"matches"`
	Count          int         `json:"count"`
	Truncated      bool        `json:"truncated"`
	ScannedBytes   int64       `json:"scannedBytes"`
	CandidateFiles int         `json:"candidateFiles"`
	FilteredFiles  int         `json:"filteredFiles"`
	ScannedFiles   int         `json:"scannedFiles"`
	resultBytes    int
	walkState
}

func (t *FileTool) grep(ctx context.Context, root *os.Root, arguments string) (value any, failed *ToolError) {
	args := grepArguments{Path: ".", Limit: 100}
	if failed := decodeArguments(arguments, &args,
		[]string{"pattern", "path", "include", "limit", "caseInsensitive", "includeHidden", "beforeContext", "afterContext"},
		[]string{"pattern"}, maxArguments); failed != nil {
		return nil, failed
	}
	if args.Pattern == "" || len(args.Pattern) > maxPatternBytes || args.Limit < 1 || args.Limit > 1000 {
		return nil, failure("INVALID_ARGUMENTS", "pattern must contain 1..8192 bytes and limit must be between 1 and 1000.")
	}
	if args.BeforeContext < 0 || args.BeforeContext > 20 || args.AfterContext < 0 || args.AfterContext > 20 {
		return nil, failure("INVALID_ARGUMENTS", "beforeContext and afterContext must be between 0 and 20.")
	}
	expression := args.Pattern
	if args.CaseInsensitive {
		expression = "(?i)" + expression
	}
	pattern, err := regexp.Compile(expression)
	if err != nil {
		return nil, failure("INVALID_PATTERN", err.Error())
	}
	var include *pathPattern
	if args.Include != nil {
		compiled, failed := compilePattern(*args.Include)
		if failed != nil {
			return nil, failed
		}
		include = &compiled
	}
	access, failed := t.openReadAccess(ctx, root, args.Path)
	if failed != nil {
		return nil, failed
	}
	defer func() { failed = access.finish(value, failed, false) }()
	root, name := access.root, access.name
	info, err := root.Lstat(name)
	if err != nil {
		return nil, fileError("inspect search root", name, err)
	}
	if info.Mode()&os.ModeSymlink != 0 {
		return nil, failure("SYMLINK_NOT_ALLOWED", "grep does not follow symbolic links.")
	}
	if !info.IsDir() && !info.Mode().IsRegular() {
		return nil, failure("NOT_A_FILE", "grep path must be a directory or a regular file.")
	}
	directory := name
	if !info.IsDir() {
		directory = filepath.Dir(name)
	}
	result := grepResult{Source: "text", Matches: []textMatch{}, walkState: walkState{Complete: true}}
	visit := func(file string) (bool, *ToolError) {
		result.CandidateFiles++
		relative, failed := relativeSearchName(directory, file)
		if failed != nil {
			return false, failed
		}
		if include != nil && !include.matches(relative) {
			result.FilteredFiles++
			return false, nil
		}
		stop := grepFile(ctx, root, file, access.display(file), pattern, args, &result)
		return stop, nil
	}
	if info.IsDir() {
		if failed := walkFiles(ctx, root, name, args.IncludeHidden, &result.walkState, visit); failed != nil {
			return nil, failed
		}
	} else if !excludedPath(name, args.IncludeHidden) {
		if _, failed := visit(name); failed != nil {
			return nil, failed
		}
	}
	for i := range result.Issues {
		result.Issues[i].Path = access.display(result.Issues[i].Path)
	}
	result.Count = len(result.Matches)
	for {
		encoded, err := encodeJSON(result)
		if err != nil {
			return nil, failure("RESULT_ENCODING_ERROR", err.Error())
		}
		if len(encoded) <= 1024*1024 {
			break
		}
		if len(result.Matches) == 0 {
			return nil, failure("RESULT_TOO_LARGE", "Search metadata exceeds the result budget.")
		}
		result.Matches = result.Matches[:len(result.Matches)-1]
		result.Count = len(result.Matches)
		result.Complete, result.Truncated, result.StopReason = false, true, "result_limit"
	}
	if !result.Complete {
		result.Truncated = true
	}
	return result, nil
}

func grepFile(ctx context.Context, root *os.Root, name, displayName string, pattern *regexp.Regexp, args grepArguments, result *grepResult) (stop bool) {
	if binaryExtension(name) {
		result.issue(name, "binary", false)
		return false
	}
	file, before, failed := openRegular(root, name)
	if failed != nil {
		result.issue(name, failed.Message, true)
		return false
	}
	start := len(result.Matches)
	startBytes := result.resultBytes
	result.ScannedFiles++
	var pending []int
	var previous []contextLine
	limitReached := false
	atEOF := false
	source := &searchReader{ctx: ctx, file: file, result: result}
	defer func() {
		if source.read > 0 || atEOF {
			observeFile(ctx, root, FileEvent{Operation: FileRead, Path: name})
		}
		if !atEOF {
			for _, index := range pending {
				if index < len(result.Matches) && len(result.Matches[index].After) < args.AfterContext {
					result.Matches[index].ContextTruncated = true
				}
			}
		}
		after, statErr := file.Stat()
		current, currentErr := root.Stat(name)
		closeErr := file.Close()
		if statErr != nil || currentErr != nil || closeErr != nil {
			result.Matches = result.Matches[:start]
			result.resultBytes = startBytes
			result.issue(name, "read/close failed: "+errors.Join(statErr, currentErr, closeErr).Error(), true)
		} else if !sameVersion(before, after) || !sameVersion(before, current) {
			result.Matches = result.Matches[:start]
			result.resultBytes = startBytes
			result.issue(name, "file_changed", true)
		}
	}()
	reader := bufio.NewReaderSize(source, 32*1024)
	var line []byte
	number := 1
	for {
		if ctx.Err() != nil {
			result.Complete, result.StopReason = false, "deadline"
			return true
		}
		if result.ScannedBytes >= maxSearchBytes && reader.Buffered() == 0 {
			if source.read >= before.Size() {
				atEOF = true
				return limitReached
			}
			result.Complete, result.StopReason = false, "byte_limit"
			return true
		}
		fragment, err := reader.ReadSlice('\n')
		if errors.Is(err, io.EOF) && source.read < before.Size() && result.ScannedBytes >= maxSearchBytes {
			result.Complete, result.StopReason = false, "byte_limit"
			return true
		}
		line = append(line, fragment...)
		if len(line) > maxLineBytes+2 {
			result.Matches = result.Matches[:start]
			result.resultBytes = startBytes
			result.issue(name, "line_limit", true)
			return false
		}
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		if err != nil && !errors.Is(err, io.EOF) {
			result.Matches = result.Matches[:start]
			result.resultBytes = startBytes
			result.issue(name, "read failed: "+err.Error(), true)
			return false
		}
		if len(line) == 0 && errors.Is(err, io.EOF) {
			atEOF = true
			return limitReached
		}
		content := bytes.TrimSuffix(line, []byte("\n"))
		if len(content) != len(line) {
			content = bytes.TrimSuffix(content, []byte("\r"))
		}
		if number == 1 {
			content, _ = splitBOM(content)
		}
		if len(content) > maxLineBytes {
			result.Matches = result.Matches[:start]
			result.resultBytes = startBytes
			result.issue(name, "line_limit", true)
			return false
		}
		if failed := validateText(content); failed != nil {
			result.Matches = result.Matches[:start]
			result.resultBytes = startBytes
			result.issue(name, failed.Code, failed.Code != "UNSUPPORTED_FILE_TYPE")
			return false
		}
		preview := string(content)
		truncated := false
		if utf8.RuneCount(content) > 2000 {
			preview = string([]rune(preview)[:2000])
			truncated = true
		}
		item := contextLine{Line: number, Text: preview, LineTruncated: truncated}
		active := pending[:0]
		for _, index := range pending {
			if len(result.Matches[index].After) < args.AfterContext {
				cost := jsonTextBytes(preview) + 128
				if result.resultBytes+cost > 1024*1024-4096 {
					result.Complete, result.StopReason = false, "result_limit"
					return true
				}
				result.Matches[index].After = append(result.Matches[index].After, item)
				result.resultBytes += cost
			}
			if len(result.Matches[index].After) < args.AfterContext {
				active = append(active, index)
			}
		}
		pending = active
		if !limitReached && pattern.Match(content) {
			if len(result.Matches) == args.Limit {
				result.Complete, result.Truncated, result.StopReason = false, true, "match_limit"
				limitReached = true
			} else {
				cost := jsonTextBytes(preview) + jsonTextBytes(displayName) + 256
				for _, before := range previous {
					cost += jsonTextBytes(before.Text) + 128
				}
				if result.resultBytes+cost > 1024*1024-4096 {
					result.Complete, result.StopReason = false, "result_limit"
					return true
				}
				result.Matches = append(result.Matches, textMatch{
					Path: displayName, Line: number, Text: preview, LineTruncated: truncated,
					Before: append([]contextLine(nil), previous...),
				})
				result.resultBytes += cost
				if args.AfterContext > 0 {
					pending = append(pending, len(result.Matches)-1)
				}
			}
		}
		if args.BeforeContext > 0 {
			if len(previous) == args.BeforeContext {
				copy(previous, previous[1:])
				previous = previous[:len(previous)-1]
			}
			previous = append(previous, item)
		}
		if errors.Is(err, io.EOF) {
			atEOF = true
			return limitReached
		}
		if limitReached && len(pending) == 0 {
			return true
		}
		line = line[:0]
		number++
	}
}

type searchReader struct {
	ctx    context.Context
	file   *os.File
	result *grepResult
	read   int64
}

func (r *searchReader) Read(buffer []byte) (int, error) {
	if r.ctx.Err() != nil {
		return 0, r.ctx.Err()
	}
	remaining := int64(maxSearchBytes) - r.result.ScannedBytes
	if remaining <= 0 {
		return 0, io.EOF
	}
	if int64(len(buffer)) > remaining {
		buffer = buffer[:remaining]
	}
	n, err := r.file.Read(buffer)
	r.result.ScannedBytes += int64(n)
	r.read += int64(n)
	return n, err
}
