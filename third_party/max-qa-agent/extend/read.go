package extend

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
	"unicode/utf8"
)

type readArguments struct {
	FilePath string  `json:"filePath"`
	Offset   *int    `json:"offset"`
	Limit    int     `json:"limit"`
	Cursor   *string `json:"cursor"`
	Tail     *int    `json:"tail"`
}

type directoryEntry struct {
	Name       string `json:"name"`
	Type       string `json:"type"`
	TargetType string `json:"targetType,omitempty"`
	Size       int64  `json:"size"`
	ModifiedAt string `json:"modifiedAt"`
	Mode       string `json:"mode"`
}

type readCursor struct {
	kind        string
	path        string
	root        string
	displayPath string
	info        os.FileInfo
	hash        string
	offset      int64
	line        int
	midLine     bool
	bom         bool
	entries     []directoryEntry
	index       int
	expires     time.Time
}

type textPage struct {
	Kind             string  `json:"kind"`
	Path             string  `json:"path"`
	Content          string  `json:"content"`
	StartLine        int     `json:"startLine"`
	ReturnedLines    int     `json:"returnedLines"`
	ReturnedBytes    int     `json:"returnedBytes"`
	StartsMidLine    bool    `json:"startsMidLine"`
	EndsMidLine      bool    `json:"endsMidLine"`
	Complete         bool    `json:"complete"`
	NextCursor       *string `json:"nextCursor"`
	ContentHash      *string `json:"contentHash"`
	HashState        string  `json:"hashState"`
	ContentHashScope string  `json:"contentHashScope"`
	FileBytes        int64   `json:"fileBytes"`
	BOMSkipped       bool    `json:"bomSkipped"`
}

type directoryPage struct {
	Kind       string           `json:"kind"`
	Path       string           `json:"path"`
	Entries    []directoryEntry `json:"entries"`
	Offset     int              `json:"offset"`
	Complete   bool             `json:"complete"`
	NextCursor *string          `json:"nextCursor"`
}

func (t *FileTool) saveCursor(cursor readCursor) (string, *ToolError) {
	id, err := randomID()
	if err != nil {
		return "", fileError("generate read cursor", cursor.path, err)
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	now := time.Now()
	for id, entry := range t.cursors {
		if !entry.expires.After(now) {
			delete(t.cursors, id)
		}
	}
	totalEntries := 0
	for _, entry := range t.cursors {
		totalEntries += len(entry.entries)
	}
	for len(t.cursors) >= maxCursors || totalEntries+len(cursor.entries) > maxEntries {
		oldestID := ""
		var oldest time.Time
		for id, entry := range t.cursors {
			if oldestID == "" || entry.expires.Before(oldest) {
				oldestID, oldest = id, entry.expires
			}
		}
		if oldestID == "" {
			return "", failure("RESOURCE_LIMIT", "Directory cursor snapshot exceeds the entry budget.")
		}
		totalEntries -= len(t.cursors[oldestID].entries)
		delete(t.cursors, oldestID)
	}
	cursor.expires = now.Add(cursorLifetime)
	t.cursors[id] = cursor
	return id, nil
}

func (t *FileTool) loadCursor(id, name, root string) (readCursor, *ToolError) {
	t.mu.Lock()
	defer t.mu.Unlock()
	cursor, exists := t.cursors[id]
	if !exists || !cursor.expires.After(time.Now()) {
		delete(t.cursors, id)
		return readCursor{}, failure("CURSOR_EXPIRED", "Read cursor is invalid, expired or belongs to another tool instance.")
	}
	if cursor.path != name || cursor.root != root {
		return readCursor{}, failure("INVALID_CURSOR", "Read cursor belongs to a different file or root.")
	}
	return cursor, nil
}

func (t *FileTool) read(ctx context.Context, root *os.Root, arguments string) (value any, failed *ToolError) {
	args := readArguments{Limit: 2000}
	if failed := decodeArguments(arguments, &args,
		[]string{"filePath", "offset", "limit", "cursor", "tail"}, []string{"filePath"}, maxArguments); failed != nil {
		return nil, failed
	}
	if args.Limit < 1 || args.Limit > 2000 || args.Offset != nil && (*args.Offset < 1 || *args.Offset > 1<<31-1) {
		return nil, failure("INVALID_ARGUMENTS", "offset must be positive; limit must be between 1 and 2000.")
	}
	if args.Cursor != nil && (args.Offset != nil || *args.Cursor == "") {
		return nil, failure("INVALID_ARGUMENTS", "cursor must be non-empty and cannot accompany offset.")
	}
	if args.Tail != nil && (*args.Tail < 1 || *args.Tail > 2000 || args.Offset != nil || args.Cursor != nil) {
		return nil, failure("INVALID_ARGUMENTS", "tail must be between 1 and 2000 and cannot accompany offset or cursor.")
	}
	access, failed := t.openReadAccess(ctx, root, args.FilePath)
	if failed != nil {
		return nil, failed
	}
	defer func() { failed = access.finish(value, failed, false) }()
	root, name := access.root, access.name
	info, err := root.Stat(name)
	if err != nil {
		return nil, fileError("inspect", name, err)
	}
	var cursor *readCursor
	if args.Cursor != nil {
		loaded, failed := t.loadCursor(*args.Cursor, name, root.Name())
		if failed != nil {
			return nil, failed
		}
		if !os.SameFile(loaded.info, info) {
			return nil, failure("FILE_CHANGED", "Read target was replaced.")
		}
		cursor = &loaded
	}
	if info.IsDir() {
		if args.Tail != nil {
			return nil, failure("INVALID_ARGUMENTS", "tail is only supported for text files.")
		}
		if cursor != nil && cursor.kind != "directory" {
			return nil, failure("INVALID_CURSOR", "Cursor is not a directory cursor.")
		}
		return t.readDirectory(ctx, root, name, args, cursor)
	}
	if !info.Mode().IsRegular() {
		return nil, failure("UNSUPPORTED_FILE_TYPE", "Only regular UTF-8 files and directories can be read.")
	}
	if cursor != nil && cursor.kind != "text" {
		return nil, failure("INVALID_CURSOR", "Cursor is not a text cursor.")
	}
	return t.readText(ctx, root, name, args, cursor)
}

func (t *FileTool) readDirectory(ctx context.Context, root *os.Root, name string, args readArguments, cursor *readCursor) (value any, failed *ToolError) {
	observed := false
	defer func() {
		if observed || value != nil {
			observeFile(ctx, root, FileEvent{Operation: FileRead, Path: name, IsDir: true})
		}
	}()
	var state readCursor
	if cursor != nil {
		state = *cursor
	} else {
		file, err := root.OpenFile(name, readOpenFlags(), 0)
		if err != nil {
			return nil, fileError("open directory", name, err)
		}
		info, statErr := file.Stat()
		if statErr != nil || !info.IsDir() {
			closeErr := file.Close()
			if statErr != nil || closeErr != nil {
				return nil, fileError("inspect directory", name, errors.Join(statErr, closeErr))
			}
			return nil, failure("FILE_CHANGED", "Directory changed while opening it.")
		}
		entries, readErr := file.ReadDir(maxEntries + 1)
		observed = len(entries) > 0 || readErr == nil || errors.Is(readErr, io.EOF)
		closeErr := file.Close()
		if readErr != nil && !errors.Is(readErr, io.EOF) || closeErr != nil {
			return nil, fileError("read directory", name, errors.Join(readErr, closeErr))
		}
		if len(entries) > maxEntries {
			return nil, failure("RESOURCE_LIMIT", "Directory exceeds the 100000-entry snapshot limit.")
		}
		state = readCursor{kind: "directory", path: name, root: root.Name(), info: info, entries: make([]directoryEntry, 0, len(entries))}
		for _, entry := range entries {
			if ctx.Err() != nil {
				return nil, contextError(ctx)
			}
			item := directoryEntry{Name: entry.Name(), Type: "other"}
			metadata, err := root.Lstat(filepath.Join(name, entry.Name()))
			if err != nil {
				return nil, fileError("inspect directory entry", entry.Name(), err)
			}
			item.Size, item.ModifiedAt, item.Mode = metadata.Size(), metadata.ModTime().UTC().Format(time.RFC3339Nano), permissionString(metadata)
			switch {
			case metadata.IsDir():
				item.Type = "directory"
			case metadata.Mode()&os.ModeSymlink != 0:
				item.Type, item.TargetType = "symlink", "unresolved"
				if target, err := root.Stat(filepath.Join(name, entry.Name())); err == nil {
					switch {
					case target.IsDir():
						item.TargetType = "directory"
					case target.Mode().IsRegular():
						item.TargetType = "file"
					default:
						item.TargetType = "other"
					}
				}
			case metadata.Mode().IsRegular():
				item.Type = "file"
			}
			state.entries = append(state.entries, item)
		}
		rank := map[string]int{"directory": 0, "file": 1, "symlink": 2, "other": 3}
		sort.Slice(state.entries, func(i, j int) bool {
			a, b := state.entries[i], state.entries[j]
			if rank[a.Type] != rank[b.Type] {
				return rank[a.Type] < rank[b.Type]
			}
			return a.Name < b.Name
		})
		if args.Offset != nil {
			state.index = *args.Offset - 1
		}
	}
	if state.index >= len(state.entries) && !(state.index == 0 && len(state.entries) == 0) {
		return nil, failure("OFFSET_OUT_OF_RANGE", "Directory entry offset is out of range.")
	}
	placeholder := strings.Repeat("0", 36)
	page := directoryPage{
		Kind: "directory", Path: t.resultPath(root, name), Entries: []directoryEntry{},
		Offset: state.index + 1, NextCursor: &placeholder,
	}
	for state.index < len(state.entries) && len(page.Entries) < args.Limit {
		page.Entries = append(page.Entries, state.entries[state.index])
		encoded, err := encodeJSON(page)
		if err != nil {
			return nil, failure("RESULT_ENCODING_ERROR", err.Error())
		}
		if len(encoded) > maxPageBytes {
			page.Entries = page.Entries[:len(page.Entries)-1]
			break
		}
		state.index++
	}
	if len(page.Entries) == 0 && state.index < len(state.entries) {
		return nil, failure("RESULT_TOO_LARGE", "One directory entry exceeds the page budget.")
	}
	page.Complete = state.index == len(state.entries)
	page.NextCursor = nil
	if !page.Complete {
		id, failed := t.saveCursor(state)
		if failed != nil {
			return nil, failed
		}
		page.NextCursor = &id
	}
	return page, nil
}

func (t *FileTool) readText(ctx context.Context, root *os.Root, name string, args readArguments, cursor *readCursor) (value any, failed *ToolError) {
	if binaryExtension(name) {
		return nil, failure("UNSUPPORTED_FILE_TYPE", "Binary and media files are not supported.")
	}
	file, info, failed := openRegular(root, name)
	if failed != nil {
		return nil, failed
	}
	defer func() {
		if err := file.Close(); err != nil && failed == nil {
			failed = fileError("close", name, err)
		}
	}()
	observed, hash := false, ""
	defer func() {
		if observed {
			observeFile(ctx, root, FileEvent{Operation: FileRead, Path: name, ContentHash: hash})
		}
	}()
	state := readCursor{kind: "text", path: name, root: root.Name(), displayPath: t.resultPath(root, name), info: info, line: 1}
	var source io.ReadSeeker = file
	if info.Size() <= maxFileBytes {
		snapshot, failed := readSnapshot(ctx, root, name)
		if failed != nil {
			return nil, failed
		}
		observed, hash = true, snapshot.hash
		if !sameVersion(snapshot.info, info) {
			return nil, failure("FILE_CHANGED", "File changed before page creation.")
		}
		if failed := validateText(snapshot.data); failed != nil {
			return nil, failed
		}
		state.hash = snapshot.hash
		_, bom := splitBOM(snapshot.data)
		state.bom = bom
		if bom {
			state.offset = 3
		}
		source = bytes.NewReader(snapshot.data)
		if cursor != nil {
			if cursor.hash != state.hash || !sameVersion(cursor.info, info) {
				return nil, failure("FILE_CHANGED", "File changed since the previous page.")
			}
			state.offset, state.line, state.midLine = cursor.offset, cursor.line, cursor.midLine
			state.bom = cursor.bom
		}
	} else {
		source = observedReadSeeker{ReadSeeker: file, observed: &observed}
		if cursor != nil {
			if !sameVersion(cursor.info, info) || cursor.hash != "" {
				return nil, failure("FILE_CHANGED", "File changed since the previous page.")
			}
			state.offset, state.line, state.midLine = cursor.offset, cursor.line, cursor.midLine
			state.bom = cursor.bom
		} else {
			sample := make([]byte, 4096)
			n, err := file.ReadAt(sample, 0)
			observed = n > 0 || errors.Is(err, io.EOF)
			if err != nil && !errors.Is(err, io.EOF) {
				return nil, fileError("sample file", name, err)
			}
			if bytes.IndexByte(sample[:n], 0) >= 0 {
				return nil, failure("UNSUPPORTED_FILE_TYPE", "Binary content is not supported.")
			}
			if n >= 3 && bytes.Equal(sample[:3], []byte{0xef, 0xbb, 0xbf}) {
				state.offset = 3
				state.bom = true
			}
		}
	}
	if args.Tail != nil {
		offset, line, failed := tailPosition(ctx, source, state.offset, info.Size(), *args.Tail)
		if failed != nil {
			return nil, failed
		}
		state.offset, state.line = offset, line
	}
	if _, err := source.Seek(state.offset, io.SeekStart); err != nil {
		return nil, fileError("seek", name, err)
	}
	reader := bufio.NewReaderSize(source, 32*1024)
	if cursor == nil && args.Offset != nil {
		target := *args.Offset
		start := state.offset
		for state.line < target {
			if ctx.Err() != nil {
				return nil, contextError(ctx)
			}
			if state.offset-start >= 64*1024*1024 {
				id, failed := t.saveCursor(state)
				if failed != nil {
					return nil, failed
				}
				err := failure("READ_SCAN_LIMIT", "Line offset scan reached 64 MiB before the requested line.")
				err.Data = map[string]any{"nextCursor": id, "line": state.line}
				return nil, err
			}
			r, size, err := reader.ReadRune()
			if errors.Is(err, io.EOF) {
				return nil, failure("OFFSET_OUT_OF_RANGE", "Line offset is beyond the end of the file.")
			}
			if err != nil {
				return nil, fileError("scan line offset", name, err)
			}
			if r == utf8.RuneError && size == 1 {
				return nil, failure("INVALID_ENCODING", "Invalid UTF-8 while locating the requested line.")
			}
			state.offset += int64(size)
			state.midLine = r != '\n'
			if r == '\n' {
				state.line++
			}
		}
	}
	page, next, failed := makeTextPage(ctx, reader, state, args.Limit)
	if failed != nil {
		return nil, failed
	}
	if page.ReturnedLines == 0 && page.Complete && state.line > 1 {
		return nil, failure("OFFSET_OUT_OF_RANGE", "Line offset is beyond the last content line.")
	}
	after, err := file.Stat()
	if err != nil {
		return nil, fileError("inspect after page read", name, err)
	}
	current, err := root.Stat(name)
	if err != nil {
		return nil, fileError("inspect current path", name, err)
	}
	if !sameVersion(info, after) || !sameVersion(info, current) {
		return nil, failure("FILE_CHANGED", "File changed during page creation.")
	}
	if !page.Complete {
		id, failed := t.saveCursor(next)
		if failed != nil {
			return nil, failed
		}
		page.NextCursor = &id
	}
	return page, nil
}

type observedReadSeeker struct {
	io.ReadSeeker
	observed *bool
}

func (r observedReadSeeker) Read(buffer []byte) (int, error) {
	n, err := r.ReadSeeker.Read(buffer)
	if n > 0 || errors.Is(err, io.EOF) {
		*r.observed = true
	}
	return n, err
}

func makeTextPage(ctx context.Context, reader *bufio.Reader, state readCursor, limit int) (textPage, readCursor, *ToolError) {
	page := textPage{
		Kind: "text", Path: state.displayPath, StartLine: state.line,
		StartsMidLine: state.midLine, HashState: "notComputed",
		ContentHashScope: "file", FileBytes: state.info.Size(), BOMSkipped: state.bom,
	}
	if state.hash != "" {
		hash := state.hash
		page.ContentHash, page.HashState = &hash, "verified"
	}
	placeholder := strings.Repeat("0", 36)
	probe := page
	probe.NextCursor, probe.ReturnedBytes, probe.ReturnedLines = &placeholder, maxPageBytes, 2000
	base, err := encodeJSON(probe)
	if err != nil {
		return page, state, failure("RESULT_ENCODING_ERROR", err.Error())
	}
	budget := maxPageBytes - len(base)
	var content strings.Builder
	runesOnLine := 0
	lineStarted := false
	for {
		if ctx.Err() != nil {
			return page, state, contextError(ctx)
		}
		r, size, err := reader.ReadRune()
		if errors.Is(err, io.EOF) {
			page.Complete = true
			break
		}
		if err != nil {
			return page, state, fileError("read page", state.path, err)
		}
		if r == utf8.RuneError && size == 1 {
			return page, state, failure("INVALID_ENCODING", "File page contains invalid UTF-8.")
		}
		if r == 0 || r < 0x09 || r > 0x0d && r < 0x20 {
			return page, state, failure("UNSUPPORTED_FILE_TYPE", "File page contains binary control characters.")
		}
		chunk := string(r)
		newline := r == '\n'
		if r == '\r' {
			if next, _ := reader.Peek(1); len(next) == 1 && next[0] == '\n' {
				if _, err := reader.ReadByte(); err != nil {
					return page, state, fileError("read CRLF", state.path, err)
				}
				chunk, size, newline = "\r\n", 2, true
			}
		}
		if !lineStarted && page.ReturnedLines >= limit || !newline && runesOnLine >= 2000 {
			break
		}
		cost := jsonTextBytes(chunk)
		if cost > budget {
			break
		}
		if !lineStarted {
			page.ReturnedLines++
			lineStarted = true
		}
		content.WriteString(chunk)
		budget -= cost
		state.offset += int64(size)
		state.midLine = !newline
		if newline {
			state.line++
			runesOnLine, lineStarted = 0, false
		} else {
			runesOnLine++
		}
	}
	page.Content = content.String()
	page.ReturnedBytes = len(page.Content)
	page.EndsMidLine = !page.Complete && state.midLine
	if page.ReturnedBytes == 0 && !page.Complete {
		return page, state, failure("RESULT_TOO_LARGE", "Page metadata leaves no room for content.")
	}
	return page, state, nil
}

func tailPosition(ctx context.Context, source io.ReadSeeker, start, size int64, tail int) (int64, int, *ToolError) {
	if size-start > 64*1024*1024 {
		return 0, 0, failure("READ_SCAN_LIMIT", "tail line numbering requires scanning at most 64 MiB.")
	}
	if _, err := source.Seek(start, io.SeekStart); err != nil {
		return 0, 0, fileError("seek tail scan", "", err)
	}
	starts := make([]int64, tail+1)
	starts[0] = start
	count, position := 1, start
	lastNewline := false
	buffer := make([]byte, 32*1024)
	for {
		if ctx.Err() != nil {
			return 0, 0, contextError(ctx)
		}
		n, err := source.Read(buffer)
		for i, value := range buffer[:n] {
			lastNewline = value == '\n'
			if lastNewline {
				starts[count%len(starts)] = position + int64(i) + 1
				count++
			}
		}
		position += int64(n)
		if position-start > 64*1024*1024 {
			return 0, 0, failure("READ_SCAN_LIMIT", "File grew beyond the tail scan limit.")
		}
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return 0, 0, fileError("scan tail", "", err)
		}
	}
	lines := count
	if lastNewline {
		lines--
	}
	index := max(0, lines-tail)
	return starts[index%len(starts)], index + 1, nil
}

func jsonTextBytes(value string) int {
	total := 0
	for _, r := range value {
		switch {
		case r == '"' || r == '\\' || r == '\b' || r == '\f' || r == '\n' || r == '\r' || r == '\t':
			total += 2
		case r < 0x20 || r == '\u2028' || r == '\u2029':
			total += 6
		default:
			total += utf8.RuneLen(r)
		}
	}
	return total
}

func binaryExtension(name string) bool {
	switch strings.ToLower(filepath.Ext(name)) {
	case ".pdf", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".zip", ".gz", ".7z", ".tar",
		".exe", ".dll", ".so", ".dylib", ".class", ".jar", ".wasm", ".pyc",
		".doc", ".docx", ".xls", ".xlsx", ".ppt", ".pptx", ".bin", ".o", ".a":
		return true
	}
	return false
}
