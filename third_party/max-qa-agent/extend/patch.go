package extend

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
)

type patchChange struct {
	marker byte
	text   string
}

type patchHunk struct {
	anchor  string
	changes []patchChange
	eof     bool
}

type patchOperation struct {
	kind    string
	path    string
	target  string
	content []string
	hunks   []patchHunk
}

type preparedOperation struct {
	patchOperation
	source    fileSnapshot
	candidate []byte
}

type operationReceipt struct {
	Index         int    `json:"index"`
	Path          string `json:"path"`
	Operation     string `json:"operation"`
	TargetPath    string `json:"targetPath,omitempty"`
	Phase         string `json:"phase,omitempty"`
	CreatedTarget bool   `json:"createdTarget,omitempty"`
	RemovedSource bool   `json:"removedSource,omitempty"`
	BeforeHash    string `json:"beforeHash,omitempty"`
	AfterHash     string `json:"afterHash,omitempty"`
	commitReceipt
}

type patchResult struct {
	Effect          string             `json:"effect"`
	Applied         []operationReceipt `json:"applied"`
	Complete        bool               `json:"complete"`
	FailedOperation *operationReceipt  `json:"failedOperation"`
	Remaining       []operationReceipt `json:"remaining"`
}

func parsePatch(text string) ([]patchOperation, *ToolError) {
	text = strings.ReplaceAll(text, "\r\n", "\n")
	if strings.ContainsRune(text, 0) {
		return nil, failure("INVALID_PATCH", "Patch cannot contain NUL.")
	}
	lines := strings.Split(strings.TrimSuffix(text, "\n"), "\n")
	if len(lines) < 2 || lines[0] != "*** Begin Patch" || lines[len(lines)-1] != "*** End Patch" {
		return nil, failure("INVALID_PATCH", "Patch must start with *** Begin Patch and end with *** End Patch, with no surrounding text.")
	}
	var result []patchOperation
	for i := 1; i < len(lines)-1; {
		operation := patchOperation{}
		header := lines[i]
		switch {
		case strings.HasPrefix(header, "*** Add File: "):
			operation.kind, operation.path = "add", strings.TrimPrefix(header, "*** Add File: ")
		case strings.HasPrefix(header, "*** Delete File: "):
			operation.kind, operation.path = "delete", strings.TrimPrefix(header, "*** Delete File: ")
		case strings.HasPrefix(header, "*** Update File: "):
			operation.kind, operation.path = "update", strings.TrimPrefix(header, "*** Update File: ")
		default:
			return nil, failure("INVALID_PATCH", "Unexpected patch header at line "+decimal(i+1)+". Use *** Add File:, *** Delete File: or *** Update File:. Move to must immediately follow Update File, before any @@ hunk. The full move header is *** Move to: target at column 1.")
		}
		if operation.path == "" || operation.path != strings.TrimSpace(operation.path) {
			return nil, failure("INVALID_PATCH", "Patch path is empty or has ambiguous surrounding whitespace.")
		}
		i++
		if operation.kind == "update" && i < len(lines)-1 && strings.HasPrefix(lines[i], "*** Move to: ") {
			operation.kind, operation.target = "move", strings.TrimPrefix(lines[i], "*** Move to: ")
			if operation.target == "" || operation.target != strings.TrimSpace(operation.target) {
				return nil, failure("INVALID_PATCH", "Move target is empty or has surrounding whitespace.")
			}
			i++
		}
		switch operation.kind {
		case "add":
			for i < len(lines)-1 && strings.HasPrefix(lines[i], "+") {
				operation.content = append(operation.content, lines[i][1:])
				i++
			}
			if i < len(lines)-1 && lines[i] == "" {
				return nil, failure("INVALID_PATCH", "Bare blank line at line "+decimal(i+1)+". In Add File, encode an empty content line as +.")
			}
		case "delete":
		case "update", "move":
			for i < len(lines)-1 && !strings.HasPrefix(lines[i], "*** ") {
				header := lines[i]
				if header != "@@" && !strings.HasPrefix(header, "@@ ") {
					return nil, failure("INVALID_PATCH", "Expected @@ hunk at line "+decimal(i+1)+". For a move, use the exact column-1 header *** Move to: target immediately after *** Update File: source, before any @@ hunk.")
				}
				hunk := patchHunk{}
				if header != "@@" {
					hunk.anchor = strings.TrimPrefix(header, "@@ ")
					if hunk.anchor == "" {
						return nil, failure("INVALID_PATCH", "Empty hunk anchor.")
					}
				}
				i++
				modified := false
				for i < len(lines)-1 {
					line := lines[i]
					if line == "*** End of File" {
						hunk.eof = true
						i++
						break
					}
					if line == "@@" || strings.HasPrefix(line, "@@ ") || strings.HasPrefix(line, "*** ") {
						break
					}
					if line == "" {
						return nil, failure("INVALID_PATCH", "Bare blank line at line "+decimal(i+1)+". Use one space for empty context, + for an added empty line, or - for a deleted empty line.")
					}
					if line[0] != ' ' && line[0] != '+' && line[0] != '-' {
						return nil, failure("INVALID_PATCH", "Invalid change prefix at line "+decimal(i+1)+". Expected space, + or -.")
					}
					hunk.changes = append(hunk.changes, patchChange{marker: line[0], text: line[1:]})
					modified = modified || line[0] != ' '
					i++
				}
				if !modified {
					return nil, failure("INVALID_PATCH", "Each hunk must add or remove content. Pure moves must omit all @@ hunks.")
				}
				operation.hunks = append(operation.hunks, hunk)
				if len(operation.hunks) > 10_000 {
					return nil, failure("RESOURCE_LIMIT", "Too many patch hunks.")
				}
			}
			if operation.kind == "update" && len(operation.hunks) == 0 {
				return nil, failure("INVALID_PATCH", "Update requires at least one hunk.")
			}
		}
		result = append(result, operation)
		if len(result) > 100 {
			return nil, failure("RESOURCE_LIMIT", "Patch exceeds 100 operations.")
		}
	}
	if len(result) == 0 {
		return nil, failure("EMPTY_PATCH", "Patch has no operations.")
	}
	return result, nil
}

func operationSummary(operation preparedOperation, index int) operationReceipt {
	return operationReceipt{
		Index: index + 1, Path: filepath.ToSlash(operation.path), Operation: operation.kind,
		TargetPath: filepath.ToSlash(operation.target),
	}
}

func (t *FileTool) preparePatch(ctx context.Context, root *os.Root, operations []patchOperation, hashes map[string]string) ([]preparedOperation, *ToolError) {
	var paths []string
	var prepared []preparedOperation
	spellings := make(map[string]string)
	usedHashes := 0
	totalBytes := 0
	for _, operation := range operations {
		if ctx.Err() != nil {
			return nil, contextError(ctx)
		}
		name, failed := t.resolve(ctx, root, operation.path)
		if failed != nil {
			return nil, failed
		}
		operation.path = name
		currentPaths := []string{name}
		if operation.target != "" {
			target, failed := t.resolve(ctx, root, operation.target)
			if failed != nil {
				return nil, failed
			}
			operation.target = target
			currentPaths = append(currentPaths, target)
		}
		for _, current := range currentPaths {
			if failed := mutationPath(root, current); failed != nil {
				return nil, failed
			}
			parts := strings.Split(filepath.ToSlash(current), "/")
			for i := range parts {
				prefix := strings.Join(parts[:i+1], "/")
				folded := strings.ToLower(prefix)
				if prior, exists := spellings[folded]; exists && prior != prefix {
					return nil, failure("CONFLICTING_PATHS", "Patch paths use inconsistent spelling for a shared ancestor.")
				}
				spellings[folded] = prefix
			}
			for _, prior := range paths {
				a, b := strings.ToLower(filepath.ToSlash(prior)), strings.ToLower(filepath.ToSlash(current))
				if a == b || strings.HasPrefix(a, b+"/") || strings.HasPrefix(b, a+"/") {
					return nil, failure("CONFLICTING_PATHS", "Patch contains repeated or overlapping source/target paths.")
				}
			}
			paths = append(paths, current)
			if len(paths) > 100 {
				return nil, failure("RESOURCE_LIMIT", "Patch exceeds 100 source/target paths.")
			}
		}
		plan := preparedOperation{patchOperation: operation}
		if operation.kind == "add" {
			if failed := requireAbsent(root, name); failed != nil {
				return nil, failed
			}
			content := strings.Join(operation.content, "\n")
			if len(operation.content) != 0 {
				content += "\n"
			}
			plan.candidate = []byte(content)
		} else {
			source, failed := readSnapshot(ctx, root, name)
			if failed != nil {
				return nil, failed
			}
			if failed := validateText(source.data); failed != nil {
				return nil, failed
			}
			if hashes != nil {
				hash, exists := hashes[name]
				if !exists {
					return nil, failure("INVALID_ARGUMENTS", "expectedHashes must cover every update, delete and move source: "+filepath.ToSlash(name))
				}
				if hash != source.hash {
					return nil, failure("FILE_CHANGED", "expectedHashes does not match source: "+filepath.ToSlash(name))
				}
				usedHashes++
			}
			plan.source = source
			if operation.kind == "move" {
				if failed := requireAbsent(root, operation.target); failed != nil {
					return nil, failed
				}
			}
			if operation.kind != "delete" {
				plan.candidate = source.data
				if len(operation.hunks) != 0 {
					candidate, failed := applyHunks(ctx, source.data, operation.hunks)
					if failed != nil {
						return nil, failed
					}
					plan.candidate = candidate
				}
				if operation.kind == "update" && bytes.Equal(plan.candidate, source.data) {
					return nil, failure("NO_CHANGES", "Patch update would not change file bytes.")
				}
			}
		}
		if failed := validateText(plan.candidate); failed != nil {
			return nil, failed
		}
		totalBytes += len(plan.source.data) + len(plan.candidate)
		if totalBytes > maxFileBytes {
			return nil, failure("RESOURCE_LIMIT", "Patch source snapshots plus prepared candidates exceed 20 MiB.")
		}
		prepared = append(prepared, plan)
	}
	if usedHashes != len(hashes) {
		return nil, failure("INVALID_ARGUMENTS", "expectedHashes contains a path that is not an update, delete or move source.")
	}
	return prepared, nil
}

func verifyOperation(ctx context.Context, root *os.Root, plan preparedOperation) *ToolError {
	if plan.kind == "add" {
		return requireAbsent(root, plan.path)
	}
	if failed := verifySnapshot(ctx, root, plan.path, plan.source); failed != nil {
		return failed
	}
	if plan.kind == "move" {
		return requireAbsent(root, plan.target)
	}
	return nil
}

func applyPrepared(ctx context.Context, root *os.Root, plan preparedOperation, index int) (receipt operationReceipt, failed *ToolError) {
	receipt = operationSummary(plan, index)
	receipt.BeforeHash = plan.source.hash
	if plan.kind != "delete" {
		receipt.AfterHash = digest(plan.candidate)
	}
	defer func() {
		switch plan.kind {
		case "add", "update":
			observeCommit(ctx, root, plan.path, receipt.BeforeHash, receipt.AfterHash, receipt.commitReceipt)
		case "move":
			if receipt.RemovedSource {
				observeFile(ctx, root, FileEvent{
					Operation: FileMove, Path: plan.path, TargetPath: plan.target,
					BeforeHash: receipt.BeforeHash, AfterHash: receipt.AfterHash,
				})
			} else if receipt.CreatedTarget {
				observeCommit(ctx, root, plan.target, "", receipt.AfterHash, receipt.commitReceipt)
			}
		case "delete":
			if receipt.RemovedSource {
				observeFile(ctx, root, FileEvent{Operation: FileDelete, Path: plan.path, BeforeHash: receipt.BeforeHash})
			}
		}
	}()
	switch plan.kind {
	case "add":
		receipt.Phase = "create"
		committed, failed := commitFile(ctx, root, plan.path, plan.candidate, nil)
		receipt.commitReceipt, receipt.CreatedTarget = committed, committed.Committed
		if failed != nil {
			return receipt, failed
		}
	case "update":
		receipt.Phase = "update"
		committed, failed := commitFile(ctx, root, plan.path, plan.candidate, &plan.source)
		receipt.commitReceipt = committed
		if failed != nil {
			return receipt, failed
		}
	case "move":
		receipt.Phase = "create_target"
		committed, failed := commitFile(ctx, root, plan.target, plan.candidate, nil)
		receipt.commitReceipt, receipt.CreatedTarget = committed, committed.Committed
		if failed != nil {
			return receipt, failed
		}
		receipt.Phase = "remove_source"
		if failed := verifySnapshot(ctx, root, plan.path, plan.source); failed != nil {
			return receipt, failed
		}
		if ctx.Err() != nil {
			return receipt, contextError(ctx)
		}
		if err := root.Remove(plan.path); err != nil {
			return receipt, fileError("remove move source", plan.path, err)
		}
		receipt.RemovedSource = true
		if failed := syncParent(root, plan.path); failed != nil {
			return receipt, failed
		}
	case "delete":
		receipt.Phase = "delete"
		if failed := verifySnapshot(ctx, root, plan.path, plan.source); failed != nil {
			return receipt, failed
		}
		if ctx.Err() != nil {
			return receipt, contextError(ctx)
		}
		if err := root.Remove(plan.path); err != nil {
			return receipt, fileError("delete", plan.path, err)
		}
		receipt.RemovedSource, receipt.Committed = true, true
		if failed := syncParent(root, plan.path); failed != nil {
			return receipt, failed
		}
	}
	receipt.Phase = "complete"
	return receipt, nil
}

func syncParent(root *os.Root, name string) *ToolError {
	directory, err := root.OpenFile(filepath.Dir(name), readOpenFlags(), 0)
	if err != nil {
		return fileError("open changed directory", name, err)
	}
	if err := errors.Join(directory.Sync(), directory.Close()); err != nil {
		return fileError("sync changed directory", name, err)
	}
	return nil
}

func (t *FileTool) applyPatch(ctx context.Context, root *os.Root, arguments string) (any, *ToolError) {
	var args struct {
		PatchText      string          `json:"patchText"`
		ExpectedHashes json.RawMessage `json:"expectedHashes"`
	}
	if failed := decodeArguments(arguments, &args, []string{"patchText", "expectedHashes"}, []string{"patchText"}, maxWriteArguments); failed != nil {
		return nil, failed
	}
	operations, failed := parsePatch(args.PatchText)
	if failed != nil {
		return nil, failed
	}
	var hashes map[string]string
	if args.ExpectedHashes != nil {
		var input map[string]string
		if err := json.Unmarshal(args.ExpectedHashes, &input); err != nil {
			return nil, failure("INVALID_ARGUMENTS", "expectedHashes must be an object of source paths to SHA256 strings.")
		}
		if len(input) > 100 {
			return nil, failure("RESOURCE_LIMIT", "expectedHashes exceeds 100 paths.")
		}
		keys := make([]string, 0, len(input))
		for key := range input {
			keys = append(keys, key)
		}
		if failed := decodeArguments(string(args.ExpectedHashes), &input, keys, nil, maxWriteArguments); failed != nil {
			return nil, failed
		}
		hashes = make(map[string]string, len(input))
		for path, hash := range input {
			if !validHash(hash) {
				return nil, failure("INVALID_ARGUMENTS", "expectedHashes values must be lowercase full-file SHA256 strings.")
			}
			name, failed := t.resolve(ctx, root, path)
			if failed != nil {
				return nil, failed
			}
			if _, exists := hashes[name]; exists {
				return nil, failure("INVALID_ARGUMENTS", "expectedHashes contains aliases for the same path.")
			}
			hashes[name] = hash
		}
	}
	plans, failed := t.preparePatch(ctx, root, operations, hashes)
	if failed != nil {
		return nil, failed
	}
	for _, plan := range plans {
		if failed := verifyOperation(ctx, root, plan); failed != nil {
			return nil, failed
		}
	}
	return executePatch(ctx, root, plans)
}

func executePatch(ctx context.Context, root *os.Root, plans []preparedOperation) (any, *ToolError) {
	result := patchResult{Effect: "applied", Applied: []operationReceipt{}, Remaining: []operationReceipt{}}
	for i, plan := range plans {
		receipt, failed := applyPrepared(ctx, root, plan, i)
		if failed != nil {
			result.FailedOperation = &receipt
			for j := i + 1; j < len(plans); j++ {
				result.Remaining = append(result.Remaining, operationSummary(plans[j], j))
			}
			result.Effect = "none"
			if len(result.Applied) > 0 || receipt.Committed || receipt.RemovedSource ||
				len(receipt.CreatedDirectories) > 0 || receipt.ResidualTemporary != "" {
				result.Effect = "partial"
			}
			failed.Effect, failed.Data = result.Effect, result
			return nil, failed
		}
		result.Applied = append(result.Applied, receipt)
	}
	result.Complete = true
	return result, nil
}
