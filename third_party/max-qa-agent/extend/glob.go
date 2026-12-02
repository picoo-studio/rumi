package extend

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"path/filepath"
	"sort"
	"strings"
)

type pathPattern struct {
	alternatives [][]string
}

func compilePattern(pattern string) (pathPattern, *ToolError) {
	if pattern == "" || len(pattern) > maxPatternBytes || strings.ContainsRune(pattern, 0) || path.IsAbs(pattern) {
		return pathPattern{}, failure("INVALID_GLOB", "Glob must be a non-empty relative pattern of at most 8 KiB.")
	}
	patterns := []string{pattern}
	for {
		expanded := false
		var next []string
		for _, current := range patterns {
			start, end, failed := alternativeRange(current)
			if failed != nil {
				return pathPattern{}, failed
			}
			if start < 0 {
				next = append(next, current)
				continue
			}
			body := current[start+1 : end]
			choices := strings.Split(body, ",")
			if len(choices) < 2 {
				return pathPattern{}, failure("INVALID_GLOB", "Glob alternatives must contain a comma.")
			}
			for _, choice := range choices {
				if choice == "" {
					return pathPattern{}, failure("INVALID_GLOB", "Empty glob alternative is not supported.")
				}
				next = append(next, current[:start]+choice+current[end+1:])
			}
			expanded = true
		}
		if len(next) > 64 {
			return pathPattern{}, failure("INVALID_GLOB", "Glob expands to more than 64 alternatives.")
		}
		patterns = next
		if !expanded {
			break
		}
	}
	result := pathPattern{}
	for _, current := range patterns {
		segments := strings.Split(current, "/")
		if len(segments) > 128 {
			return pathPattern{}, failure("INVALID_GLOB", "Glob has too many path segments.")
		}
		for _, segment := range segments {
			if segment == "" || segment == "." || segment == ".." {
				return pathPattern{}, failure("INVALID_GLOB", "Glob cannot contain empty, . or .. path segments.")
			}
			if segment == "**" {
				continue
			}
			if strings.Contains(segment, "**") {
				return pathPattern{}, failure("INVALID_GLOB", "** must be an entire path segment.")
			}
			if _, err := path.Match(segment, ""); err != nil {
				return pathPattern{}, failure("INVALID_GLOB", "Invalid glob: "+err.Error())
			}
		}
		result.alternatives = append(result.alternatives, segments)
	}
	return result, nil
}

func alternativeRange(pattern string) (int, int, *ToolError) {
	start := -1
	inClass := false
	for i := 0; i < len(pattern); i++ {
		switch pattern[i] {
		case '\\':
			i++
		case '[':
			inClass = true
		case ']':
			inClass = false
		case '{':
			if !inClass {
				if start >= 0 {
					return -1, -1, failure("INVALID_GLOB", "Nested glob alternatives are not supported.")
				}
				start = i
			}
		case '}':
			if !inClass {
				if start < 0 {
					return -1, -1, failure("INVALID_GLOB", "Unmatched brace in glob.")
				}
				return start, i, nil
			}
		}
	}
	if start >= 0 {
		return -1, -1, failure("INVALID_GLOB", "Unterminated glob alternatives.")
	}
	return -1, -1, nil
}

func (p pathPattern) matches(name string) bool {
	parts := strings.Split(filepath.ToSlash(name), "/")
	for _, segments := range p.alternatives {
		states := make([]bool, len(parts)+1)
		states[0] = true
		for _, segment := range segments {
			next := make([]bool, len(parts)+1)
			if segment == "**" {
				seen := false
				for i := range states {
					seen = seen || states[i]
					next[i] = seen
				}
			} else {
				for i := 1; i < len(next); i++ {
					match, _ := path.Match(segment, parts[i-1])
					next[i] = states[i-1] && match
				}
			}
			states = next
		}
		if states[len(parts)] {
			return true
		}
	}
	return false
}

type searchIssue struct {
	Path   string `json:"path"`
	Reason string `json:"reason"`
}

type walkState struct {
	Complete       bool          `json:"complete"`
	StopReason     string        `json:"stopReason,omitempty"`
	VisitedEntries int           `json:"visitedEntries"`
	SkippedLinks   int           `json:"skippedSymlinks"`
	Issues         []searchIssue `json:"issues,omitempty"`
	IssueCount     int           `json:"issueCount"`
}

func (s *walkState) issue(name, reason string, incomplete bool) {
	s.IssueCount++
	if len(s.Issues) < 128 {
		s.Issues = append(s.Issues, searchIssue{Path: filepath.ToSlash(name), Reason: reason})
	}
	if incomplete {
		s.Complete = false
		if s.StopReason == "" {
			s.StopReason = "unreadable"
		}
	}
}

func excludedPath(name string, hidden bool) bool {
	for _, segment := range strings.Split(filepath.ToSlash(name), "/") {
		if segment == ".git" || !hidden && strings.HasPrefix(segment, ".") && segment != "." {
			return true
		}
	}
	return false
}

func walkFiles(ctx context.Context, root *os.Root, directory string, hidden bool, state *walkState, visit func(string) (bool, *ToolError)) *ToolError {
	var failed *ToolError
	var walk func(string, int) bool
	walk = func(directory string, depth int) bool {
		if ctx.Err() != nil {
			state.Complete, state.StopReason = false, "deadline"
			return true
		}
		if excludedPath(directory, hidden) {
			return false
		}
		if depth > 128 {
			state.issue(directory, "depth_limit", true)
			return false
		}
		file, err := root.OpenFile(directory, readOpenFlags(), 0)
		if err != nil {
			if depth == 0 {
				failed = fileError("open search root", directory, err)
				return true
			}
			state.issue(directory, err.Error(), true)
			return false
		}
		remaining := maxEntries - state.VisitedEntries
		entries, readErr := file.ReadDir(remaining + 1)
		closeErr := file.Close()
		if readErr != nil && !errors.Is(readErr, io.EOF) || closeErr != nil {
			err := errors.Join(readErr, closeErr)
			if depth == 0 {
				failed = fileError("read search root", directory, err)
				return true
			}
			state.issue(directory, err.Error(), true)
			return false
		}
		if len(entries) > remaining {
			state.VisitedEntries = maxEntries
			state.Complete, state.StopReason = false, "scan_limit"
			return true
		}
		sort.Slice(entries, func(i, j int) bool { return entries[i].Name() < entries[j].Name() })
		for _, entry := range entries {
			if ctx.Err() != nil {
				state.Complete, state.StopReason = false, "deadline"
				return true
			}
			if state.VisitedEntries >= maxEntries {
				state.Complete, state.StopReason = false, "scan_limit"
				return true
			}
			state.VisitedEntries++
			name := filepath.Join(directory, entry.Name())
			if excludedPath(name, hidden) {
				continue
			}
			info, err := root.Lstat(name)
			if err != nil {
				state.issue(name, err.Error(), true)
				continue
			}
			if info.Mode()&os.ModeSymlink != 0 {
				state.SkippedLinks++
				continue
			}
			if info.IsDir() {
				if walk(name, depth+1) {
					return true
				}
				continue
			}
			if !info.Mode().IsRegular() {
				state.issue(name, "special_file", false)
				continue
			}
			stop, visitErr := visit(name)
			if visitErr != nil {
				failed = visitErr
				return true
			}
			if stop {
				return true
			}
		}
		return false
	}
	walk(directory, 0)
	return failed
}

type globArguments struct {
	Pattern       string `json:"pattern"`
	Path          string `json:"path"`
	Limit         int    `json:"limit"`
	IncludeHidden bool   `json:"includeHidden"`
}

type globResult struct {
	Paths     []string `json:"paths"`
	Count     int      `json:"count"`
	Truncated bool     `json:"truncated"`
	walkState
}

func (t *FileTool) glob(ctx context.Context, root *os.Root, arguments string) (value any, failed *ToolError) {
	args := globArguments{Path: ".", Limit: 100}
	if failed := decodeArguments(arguments, &args,
		[]string{"pattern", "path", "limit", "includeHidden"}, []string{"pattern"}, maxArguments); failed != nil {
		return nil, failed
	}
	if args.Limit < 1 || args.Limit > 1000 {
		return nil, failure("INVALID_ARGUMENTS", "limit must be between 1 and 1000.")
	}
	pattern, failed := compilePattern(args.Pattern)
	if failed != nil {
		return nil, failed
	}
	access, failed := t.openReadAccess(ctx, root, args.Path)
	if failed != nil {
		return nil, failed
	}
	defer func() { failed = access.finish(value, failed, false) }()
	root, directory := access.root, access.name
	info, err := root.Lstat(directory)
	if err != nil {
		return nil, fileError("inspect search root", directory, err)
	}
	if !info.IsDir() {
		return nil, failure("NOT_A_DIRECTORY", "glob path must be a directory.")
	}
	result := globResult{Paths: []string{}, walkState: walkState{Complete: true}}
	failed = walkFiles(ctx, root, directory, args.IncludeHidden, &result.walkState, func(name string) (bool, *ToolError) {
		relative, err := filepath.Rel(directory, name)
		if err != nil {
			return false, fileError("resolve match", name, err)
		}
		if !pattern.matches(relative) {
			return false, nil
		}
		if len(result.Paths) == args.Limit {
			result.Complete, result.Truncated, result.StopReason = false, true, "match_limit"
			return true, nil
		}
		result.Paths = append(result.Paths, access.display(name))
		return false, nil
	})
	if failed != nil {
		return nil, failed
	}
	for i := range result.Issues {
		result.Issues[i].Path = access.display(result.Issues[i].Path)
	}
	result.Count = len(result.Paths)
	for {
		encoded, err := encodeJSON(result)
		if err != nil {
			return nil, failure("RESULT_ENCODING_ERROR", err.Error())
		}
		if len(encoded) <= 1024*1024 {
			break
		}
		if len(result.Paths) == 0 {
			return nil, failure("RESULT_TOO_LARGE", "Search metadata exceeds the result budget.")
		}
		result.Paths = result.Paths[:len(result.Paths)-1]
		result.Count = len(result.Paths)
		result.Complete, result.Truncated, result.StopReason = false, true, "result_limit"
	}
	if !result.Complete {
		result.Truncated = true
	}
	return result, nil
}

func relativeSearchName(directory, name string) (string, *ToolError) {
	relative, err := filepath.Rel(directory, name)
	if err != nil {
		return "", failure("INVALID_ARGUMENTS", fmt.Sprintf("Cannot resolve search path: %v", err))
	}
	return relative, nil
}
