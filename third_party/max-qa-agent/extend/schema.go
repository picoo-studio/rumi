package extend

import (
	"agent/core"
	"fmt"
)

func stringField(description string) map[string]any {
	return map[string]any{"type": "string", "description": description}
}

func integerField(description string, minimum, maximum int) map[string]any {
	return map[string]any{
		"type": "integer", "description": description, "minimum": minimum, "maximum": maximum,
	}
}

func objectSchema(properties map[string]any, required ...string) map[string]any {
	return map[string]any{
		"type": "object", "properties": properties, "required": required, "additionalProperties": false,
	}
}

func (t *FileTool) Functions() ([]core.ToolDescriptor, error) {
	strict := false
	path := "Path relative to workdir, or an absolute path inside workdir. Use the exact stored spelling, including case. No access outside workdir."
	readPath := path
	if len(t.readOnly) > 0 {
		directories := make([]string, 0, len(t.readOnly))
		for _, root := range t.readOnly {
			directories = append(directories, root.workdir)
		}
		readPath = fmt.Sprintf("Relative paths resolve ONLY inside workdir. Absolute paths may also access these read-only roots: %q. "+
			"Use exact stored spelling, including case. Workdir results use relative paths; external results use absolute paths. "+
			"No access outside workdir and this allowlist.", directories)
	}
	return []core.ToolDescriptor{
		{
			Name: "read",
			Description: "Read a UTF-8 text file or one directory level in an allowed root. Returns JSON with raw content, " +
				"1-based line metadata, completeness and an opaque nextCursor. Pass cursor to resume long lines without losing text. " +
				"Text pages are at most 2000 lines / 50 KiB of JSON. contentHash/hashState refer to the entire original file, " +
				"including BOM and original line endings, not the displayed page. A leading BOM is omitted from content. " +
				"Binary/media files are not supported. Directory entries include size, modifiedAt and mode.",
			InputSchema: objectSchema(map[string]any{
				"filePath": stringField(readPath),
				"offset":   integerField("1-based start line, or directory entry index; default 1. Cannot accompany cursor.", 1, 1<<31-1),
				"limit":    integerField("Maximum logical lines or directory entries; default 2000.", 1, 2000),
				"cursor":   stringField("Opaque nextCursor from a previous read of this path and tool instance."),
				"tail":     integerField("Read the last N logical lines; cannot accompany offset or cursor. At most 64 MiB scanned for line numbering.", 1, 2000),
			}, "filePath"),
			Strict: &strict,
		},
		{
			Name: "glob",
			Description: "Find regular files by a glob relative to the explicit search path, without reading contents. Supports *, ?, " +
				"character classes, standalone ** segments and simple {a,b} alternatives. Returns deterministic paths and " +
				"explicit completeness. Glob matching is case-sensitive on all filesystems. Does not follow symlinks or implement .gitignore.",
			InputSchema: objectSchema(map[string]any{
				"pattern":       stringField("Non-empty relative glob, matched relative to path. Use **/*.go for all directory depths."),
				"path":          stringField(readPath + " Must be a directory; default workdir. Does not automatically search read-only roots."),
				"limit":         integerField("Maximum returned files; default 100.", 1, 1000),
				"includeHidden": map[string]any{"type": "boolean", "description": "Include dotfiles; default false. .git is always excluded."},
			}, "pattern"),
			Strict: &strict,
		},
		{
			Name: "grep",
			Description: "Search UTF-8 text by Go/RE2 regular expression, one logical line at a time. This is textual search, " +
				"not semantic symbol resolution. path may be one file or a directory in an allowed root. Returns file, 1-based line, " +
				"preview and completeness; count is returned matching lines, not all occurrences. " +
				"candidateFiles, filteredFiles and scannedFiles distinguish an empty search domain from no text matches.",
			InputSchema: objectSchema(map[string]any{
				"pattern":         stringField("Non-empty Go/RE2 regex, at most 8 KiB. No lookaround, backreferences or cross-line matching."),
				"path":            stringField(readPath + " File or directory; default workdir. Does not automatically search read-only roots."),
				"include":         stringField("Optional case-sensitive glob relative to the search root (or file parent for a single file). *.txt matches only that level; **/*.txt matches all depths."),
				"limit":           integerField("Maximum returned matching lines; default 100.", 1, 1000),
				"caseInsensitive": map[string]any{"type": "boolean", "description": "Case-insensitive regex; default false."},
				"includeHidden":   map[string]any{"type": "boolean", "description": "Include dotfiles; default false. .git is always excluded."},
				"beforeContext":   integerField("Preceding preview lines per match; default 0. Context lines do not count as matches.", 0, 20),
				"afterContext":    integerField("Following preview lines per match; default 0. Incomplete context is explicitly marked.", 0, 20),
			}, "pattern"),
			Strict: &strict,
		},
		{
			Name: "edit",
			Description: "Replace literal text in an existing UTF-8 file inside workdir. exact is the default; safe explicitly " +
				"enables conservative whitespace/context matching. Whitespace normalization preserves line boundaries. " +
				"A single replacement must be unambiguous. All mutation tools serialize together and recheck source bytes before commit. " +
				"No file creation; use write for that. Use the returned read.contentHash directly for expectedHash, not a hash of the displayed page.",
			InputSchema: objectSchema(map[string]any{
				"filePath":     stringField(path),
				"oldString":    stringField("Non-empty literal old text, not a regex."),
				"newString":    stringField("Literal replacement, possibly empty; $1 has no special meaning."),
				"replaceAll":   map[string]any{"type": "boolean", "description": "Replace all non-overlapping occurrences of one unambiguous candidate text; default false."},
				"matchMode":    map[string]any{"type": "string", "enum": []string{"exact", "safe"}, "description": "Default exact; safe explicitly enables bounded tolerant matching."},
				"expectedHash": stringField("Optional SHA256 of the entire original file, including BOM and line endings."),
			}, "filePath", "oldString", "newString"),
			SideEffect: true, Strict: &strict,
		},
		{
			Name: "write",
			Description: "Write an entire UTF-8 file inside workdir. Default mode=create is exclusive and never overwrites. " +
				"mode=overwrite or append requires an existing file and its full expectedHash. append adds the exact supplied UTF-8 bytes " +
				"without implicit separators or file creation. Returns actual hashes and effects.",
			InputSchema: objectSchema(map[string]any{
				"filePath":     stringField(path),
				"content":      stringField("Complete UTF-8 content; empty is valid. Total JSON arguments must not exceed 2 MiB."),
				"mode":         map[string]any{"type": "string", "enum": []string{"create", "overwrite", "append"}, "description": "Default create. overwrite and append require expectedHash."},
				"expectedHash": stringField("Required for overwrite/append: SHA256 of all original bytes, including BOM and CRLF."),
			}, "filePath", "content"),
			SideEffect: true, Strict: &strict,
		},
		{
			Name: "apply_patch",
			Description: "Apply a dedicated *** Begin Patch / *** End Patch patch, not a system patch command. Supports Add, Update, " +
				"Delete and Move to, all strictly inside workdir. Prepares all operations before committing sequentially. " +
				"Not a multi-file transaction: failures report applied, failedOperation and remaining inside the error text. " +
				"Add/move targets must not exist; updates require unique context; EOF markers are strict. " +
				"For a move, use *** Update File: source followed immediately by *** Move to: target, at column 1 before any @@ hunk; " +
				"pure moves omit all hunks, while move+edit is also supported. " +
				"@@ literalContext resumes matching AFTER that literal line; insertion-only hunks insert directly after it. " +
				"An insertion-only hunk without an anchor must explicitly end with *** End of File; otherwise provide unchanged context lines. " +
				"Empty context lines contain one space; added empty lines contain +. Repeated paths in one patch are rejected.",
			InputSchema: objectSchema(map[string]any{
				"patchText": stringField("Complete patch text, at most 2 MiB JSON arguments, at most 100 distinct source/target paths and 20 MiB prepared bytes."),
				"expectedHashes": map[string]any{
					"type": "object", "maxProperties": 100,
					"description":          "Optional optimistic concurrency guard. When supplied, must contain exactly every update/delete/move SOURCE path, mapped to its full-file SHA256. No add paths or move targets. All checked before any writes.",
					"additionalProperties": map[string]any{"type": "string", "pattern": "^[a-f0-9]{64}$"},
				},
			}, "patchText"),
			SideEffect: true, Strict: &strict,
		},
		{
			Name: "stat",
			Description: "Inspect file or directory metadata in an allowed root without reading text. Returns type, size in bytes, " +
				"modifiedAt (UTC RFC3339), mode (octal permissions), and optionally a full-file SHA256. Does not follow the final symlink.",
			InputSchema: objectSchema(map[string]any{
				"filePath":    stringField(readPath),
				"includeHash": map[string]any{"type": "boolean", "description": "Compute SHA256 of a regular file, up to 20 MiB; default false. No hash of directories or symlinks."},
			}, "filePath"),
			Strict: &strict,
		},
		{
			Name: "mkdir",
			Description: "Create a directory inside workdir without symlink ancestors. Existing target is an error. " +
				"Returns createdDirectories, including any parents, and explicit effects on failure.",
			InputSchema: objectSchema(map[string]any{
				"path":    stringField(path),
				"parents": map[string]any{"type": "boolean", "description": "Create missing parent directories; default true."},
			}, "path"),
			SideEffect: true, Strict: &strict,
		},
		{
			Name: "remove",
			Description: "Remove one file or empty directory inside workdir. Never recursive; cannot remove workdir, symlinks or multiply-linked files. " +
				"File deletion requires its full-file expectedHash; empty directory deletion does not accept a hash.",
			InputSchema: objectSchema(map[string]any{
				"path":         stringField(path),
				"expectedHash": stringField("Required only for regular files: full-file SHA256, available from stat(includeHash=true) or read."),
			}, "path"),
			SideEffect: true, Strict: &strict,
		},
		{
			Name: "copy",
			Description: "Copy a UTF-8 text file byte-for-byte, including BOM and line endings, from an allowed root into workdir. " +
				"Default create never overwrites; overwrite requires targetExpectedHash. Does not follow symlinks. No binary or directory copy.",
			InputSchema: objectSchema(map[string]any{
				"sourcePath":         stringField(readPath),
				"targetPath":         stringField(path),
				"mode":               map[string]any{"type": "string", "enum": []string{"create", "overwrite"}, "description": "Default create; overwrite requires an existing target."},
				"expectedHash":       stringField("Optional full-file source SHA256."),
				"targetExpectedHash": stringField("Required only for overwrite: full-file target SHA256."),
			}, "sourcePath", "targetPath"),
			SideEffect: true, Strict: &strict,
		},
	}, nil
}
