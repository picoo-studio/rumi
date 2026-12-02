package extend

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"syscall"
	"time"
)

func permissionString(info os.FileInfo) string { return fmt.Sprintf("%04o", info.Mode().Perm()) }

type statResult struct {
	Path             string  `json:"path"`
	Type             string  `json:"type"`
	Size             int64   `json:"size"`
	ModifiedAt       string  `json:"modifiedAt"`
	Mode             string  `json:"mode"`
	ContentHash      *string `json:"contentHash"`
	HashState        string  `json:"hashState"`
	ContentHashScope string  `json:"contentHashScope"`
}

func (t *FileTool) stat(ctx context.Context, root *os.Root, arguments string) (value any, failed *ToolError) {
	var args struct {
		FilePath    string `json:"filePath"`
		IncludeHash bool   `json:"includeHash"`
	}
	if failed := decodeArguments(arguments, &args, []string{"filePath", "includeHash"}, []string{"filePath"}, maxArguments); failed != nil {
		return nil, failed
	}
	access, failed := t.openReadAccess(ctx, root, args.FilePath)
	if failed != nil {
		return nil, failed
	}
	defer func() { failed = access.finish(value, failed, false) }()
	root, name := access.root, access.name
	info, err := root.Lstat(name)
	if err != nil {
		return nil, fileError("inspect", name, err)
	}
	kind := "other"
	switch {
	case info.IsDir():
		kind = "directory"
	case info.Mode()&os.ModeSymlink != 0:
		kind = "symlink"
	case info.Mode().IsRegular():
		kind = "file"
	}
	result := statResult{
		Path: access.display(name), Type: kind, Size: info.Size(),
		ModifiedAt: info.ModTime().UTC().Format(time.RFC3339Nano), Mode: permissionString(info),
		HashState: "notRequested", ContentHashScope: "file",
	}
	if args.IncludeHash {
		if !info.Mode().IsRegular() {
			return nil, failure("NOT_A_FILE", "includeHash requires a regular file, not a directory or symlink.")
		}
		snapshot, failed := readSnapshot(ctx, root, name)
		if failed != nil {
			return nil, failed
		}
		observeFile(ctx, root, FileEvent{Operation: FileRead, Path: name, ContentHash: snapshot.hash})
		if !sameVersion(info, snapshot.info) {
			return nil, failure("FILE_CHANGED", "File changed while reading metadata.")
		}
		result.ContentHash, result.HashState = &snapshot.hash, "verified"
	}
	return result, nil
}

type pathMutationResult struct {
	Path       string `json:"path"`
	Operation  string `json:"operation"`
	Effect     string `json:"effect"`
	BeforeHash string `json:"beforeHash,omitempty"`
	commitReceipt
}

func (t *FileTool) mkdir(ctx context.Context, root *os.Root, arguments string) (any, *ToolError) {
	args := struct {
		Path    string `json:"path"`
		Parents bool   `json:"parents"`
	}{Parents: true}
	if failed := decodeArguments(arguments, &args, []string{"path", "parents"}, []string{"path"}, maxArguments); failed != nil {
		return nil, failed
	}
	name, failed := t.resolve(ctx, root, args.Path)
	if failed != nil {
		return nil, failed
	}
	if failed := checkMutationPath(root, name, true); failed != nil {
		return nil, failed
	}
	if _, err := root.Lstat(name); err == nil {
		return nil, failure("FILE_EXISTS", "mkdir target already exists.")
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, fileError("inspect mkdir target", name, err)
	}
	receipt := commitReceipt{}
	if args.Parents {
		receipt.CreatedDirectories, failed = ensureParents(ctx, root, filepath.Join(name, ".mkdir-target"))
	} else if ctx.Err() != nil {
		failed = contextError(ctx)
	} else if err := root.Mkdir(name, 0755); err != nil {
		failed = fileError("create directory", name, err)
	} else {
		receipt.CreatedDirectories = []string{filepath.ToSlash(name)}
		observeFile(ctx, root, FileEvent{Operation: FileCreate, Path: name, IsDir: true})
	}
	if failed == nil {
		receipt.Committed = true
		for _, created := range receipt.CreatedDirectories {
			if failed = syncParent(root, filepath.FromSlash(created)); failed != nil {
				break
			}
		}
	}
	result := pathMutationResult{Path: filepath.ToSlash(name), Operation: "directory_created", Effect: "applied", commitReceipt: receipt}
	if failed != nil {
		failed = mutationFailure(failed, receipt)
		result.Effect = failed.Effect
		failed.Data = result
		return nil, failed
	}
	return result, nil
}

func (t *FileTool) remove(ctx context.Context, root *os.Root, arguments string) (any, *ToolError) {
	var args struct {
		Path         string  `json:"path"`
		ExpectedHash *string `json:"expectedHash"`
	}
	if failed := decodeArguments(arguments, &args, []string{"path", "expectedHash"}, []string{"path"}, maxArguments); failed != nil {
		return nil, failed
	}
	name, failed := t.resolve(ctx, root, args.Path)
	if failed != nil {
		return nil, failed
	}
	if failed := checkMutationPath(root, name, true); failed != nil {
		return nil, failed
	}
	info, err := root.Lstat(name)
	if err != nil {
		return nil, fileError("inspect removal target", name, err)
	}
	result := pathMutationResult{Path: filepath.ToSlash(name), Operation: "removed", Effect: "applied"}
	if info.IsDir() {
		if args.ExpectedHash != nil {
			return nil, failure("INVALID_ARGUMENTS", "expectedHash is not accepted for empty directories.")
		}
		current, err := root.Lstat(name)
		if err != nil {
			return nil, fileError("recheck removal target", name, err)
		}
		if !sameVersion(info, current) {
			return nil, failure("FILE_CHANGED", "Directory changed before removal.")
		}
	} else {
		if args.ExpectedHash == nil || !validHash(*args.ExpectedHash) {
			return nil, failure("INVALID_ARGUMENTS", "Removing a file requires its full-file SHA256 expectedHash.")
		}
		snapshot, failed := readSnapshot(ctx, root, name)
		if failed != nil {
			return nil, failed
		}
		if snapshot.hash != *args.ExpectedHash {
			return nil, failure("FILE_CHANGED", "expectedHash does not match the removal target.")
		}
		if failed := verifySnapshot(ctx, root, name, snapshot); failed != nil {
			return nil, failed
		}
		result.BeforeHash = snapshot.hash
	}
	if ctx.Err() != nil {
		return nil, contextError(ctx)
	}
	if err := root.Remove(name); err != nil {
		if errors.Is(err, syscall.ENOTEMPTY) || errors.Is(err, syscall.EEXIST) {
			return nil, failure("DIRECTORY_NOT_EMPTY", "remove only deletes empty directories; recursive removal is not supported.")
		}
		return nil, fileError("remove", name, err)
	}
	result.Committed = true
	observeFile(ctx, root, FileEvent{
		Operation: FileDelete, Path: name, IsDir: info.IsDir(), BeforeHash: result.BeforeHash,
	})
	if failed := syncParent(root, name); failed != nil {
		failed.Effect, failed.Data = "applied", result
		return nil, failed
	}
	return result, nil
}

func (t *FileTool) copy(ctx context.Context, root *os.Root, arguments string) (value any, failed *ToolError) {
	args := struct {
		SourcePath         string  `json:"sourcePath"`
		TargetPath         string  `json:"targetPath"`
		Mode               string  `json:"mode"`
		ExpectedHash       *string `json:"expectedHash"`
		TargetExpectedHash *string `json:"targetExpectedHash"`
	}{Mode: "create"}
	if failed := decodeArguments(arguments, &args,
		[]string{"sourcePath", "targetPath", "mode", "expectedHash", "targetExpectedHash"},
		[]string{"sourcePath", "targetPath"}, maxArguments); failed != nil {
		return nil, failed
	}
	if args.Mode != "create" && args.Mode != "overwrite" {
		return nil, failure("INVALID_ARGUMENTS", "copy mode must be create or overwrite.")
	}
	if args.ExpectedHash != nil && !validHash(*args.ExpectedHash) {
		return nil, failure("INVALID_ARGUMENTS", "expectedHash must be the full-file source SHA256.")
	}
	if args.Mode == "create" && args.TargetExpectedHash != nil ||
		args.Mode == "overwrite" && (args.TargetExpectedHash == nil || !validHash(*args.TargetExpectedHash)) {
		return nil, failure("INVALID_ARGUMENTS", "targetExpectedHash is required only for overwrite.")
	}
	access, failed := t.openReadAccess(ctx, root, args.SourcePath)
	if failed != nil {
		return nil, failed
	}
	defer func() { failed = access.finish(value, failed, true) }()
	sourceRoot, sourceName := access.root, access.name
	targetName, failed := t.resolve(ctx, root, args.TargetPath)
	if failed != nil {
		return nil, failed
	}
	if sourceRoot.Name() == root.Name() && sourceName == targetName {
		return nil, failure("CONFLICTING_PATHS", "copy source and target must differ.")
	}
	if failed := mutationPath(sourceRoot, sourceName); failed != nil {
		return nil, failed
	}
	if failed := mutationPath(root, targetName); failed != nil {
		return nil, failed
	}
	source, failed := readSnapshot(ctx, sourceRoot, sourceName)
	if failed != nil {
		return nil, failed
	}
	observeFile(ctx, sourceRoot, FileEvent{Operation: FileRead, Path: sourceName, ContentHash: source.hash})
	if failed := validateText(source.data); failed != nil {
		return nil, failed
	}
	if args.ExpectedHash != nil && source.hash != *args.ExpectedHash {
		return nil, failure("FILE_CHANGED", "expectedHash does not match the copy source.")
	}
	var expected *fileSnapshot
	if args.Mode == "overwrite" {
		target, failed := readSnapshot(ctx, root, targetName)
		if failed != nil {
			return nil, failed
		}
		if target.hash != *args.TargetExpectedHash {
			return nil, failure("FILE_CHANGED", "targetExpectedHash does not match the copy target.")
		}
		if failed := validateText(target.data); failed != nil {
			return nil, failed
		}
		expected = &target
	}
	if failed := verifySnapshot(ctx, sourceRoot, sourceName, source); failed != nil {
		return nil, failed
	}
	receipt, failed := commitFile(ctx, root, targetName, source.data, expected)
	result := mutationResult{
		Path: filepath.ToSlash(targetName), Operation: "copied", Effect: "applied",
		Bytes: len(source.data), AfterHash: source.hash, commitReceipt: receipt,
	}
	if expected != nil {
		result.BeforeHash = expected.hash
	}
	observeCommit(ctx, root, targetName, result.BeforeHash, result.AfterHash, receipt)
	if failed != nil {
		result.Effect = failed.Effect
		failed.Data = result
		return nil, failed
	}
	return result, nil
}
