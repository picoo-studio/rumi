package extend

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

type commitReceipt struct {
	Committed          bool     `json:"committed"`
	CreatedDirectories []string `json:"createdDirectories,omitempty"`
	ResidualTemporary  string   `json:"residualTemporary,omitempty"`
}

func ensureParents(ctx context.Context, root *os.Root, name string) ([]string, *ToolError) {
	var created []string
	directory := filepath.Dir(name)
	if directory == "." {
		return created, nil
	}
	parts := strings.Split(directory, string(filepath.Separator))
	for i := range parts {
		if ctx.Err() != nil {
			return created, contextError(ctx)
		}
		current := filepath.Join(parts[:i+1]...)
		info, err := root.Lstat(current)
		if err == nil {
			if !info.IsDir() || info.Mode()&os.ModeSymlink != 0 {
				return created, failure("NOT_A_DIRECTORY", "Parent must be a directory without symlinks.")
			}
			continue
		}
		if !errors.Is(err, os.ErrNotExist) {
			return created, fileError("inspect parent", current, err)
		}
		if err := root.Mkdir(current, 0755); err != nil {
			return created, fileError("create parent", current, err)
		}
		created = append(created, filepath.ToSlash(current))
		observeFile(ctx, root, FileEvent{Operation: FileCreate, Path: current, IsDir: true})
	}
	return created, nil
}

func mutationFailure(failed *ToolError, receipt commitReceipt) *ToolError {
	if receipt.Committed {
		failed.Effect = "applied"
	} else if len(receipt.CreatedDirectories) != 0 || receipt.ResidualTemporary != "" {
		failed.Effect = "partial"
	}
	failed.Data = receipt
	return failed
}

func commitFile(ctx context.Context, root *os.Root, name string, data []byte, expected *fileSnapshot) (receipt commitReceipt, failed *ToolError) {
	if ctx.Err() != nil {
		return receipt, contextError(ctx)
	}
	if expected == nil {
		if failed := requireAbsent(root, name); failed != nil {
			return receipt, failed
		}
	} else if failed := verifySnapshot(ctx, root, name, *expected); failed != nil {
		return receipt, failed
	}
	receipt.CreatedDirectories, failed = ensureParents(ctx, root, name)
	if failed != nil {
		return receipt, mutationFailure(failed, receipt)
	}
	id, err := randomID()
	if err != nil {
		return receipt, mutationFailure(fileError("generate temporary name", name, err), receipt)
	}
	temporary := filepath.Join(filepath.Dir(name), ".agent-file-"+id+".tmp")
	file, err := root.OpenFile(temporary, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		return receipt, mutationFailure(fileError("create temporary file", temporary, err), receipt)
	}
	owned, err := file.Stat()
	if err != nil {
		closeErr := file.Close()
		receipt.ResidualTemporary = filepath.ToSlash(temporary)
		return receipt, mutationFailure(fileError("inspect temporary file", temporary, errors.Join(err, closeErr)), receipt)
	}
	temporaryPresent := true
	defer func() {
		if !temporaryPresent {
			return
		}
		current, err := root.Lstat(temporary)
		if errors.Is(err, os.ErrNotExist) {
			return
		}
		if err == nil && os.SameFile(owned, current) {
			err = root.Remove(temporary)
		} else if err == nil {
			err = errors.New("temporary path no longer belongs to this call")
		}
		if err != nil {
			receipt.ResidualTemporary = filepath.ToSlash(temporary)
			if failed == nil {
				failed = fileError("clean temporary file", temporary, err)
			} else {
				failed.Message += "; temporary cleanup failed: " + err.Error()
			}
			failed.Effect, failed.Data = "partial", receipt
		}
	}()
	writeErr := error(nil)
	for offset := 0; offset < len(data); {
		if ctx.Err() != nil {
			writeErr = ctx.Err()
			break
		}
		end := min(offset+32*1024, len(data))
		n, err := file.Write(data[offset:end])
		offset += n
		if err != nil {
			writeErr = err
			break
		}
		if n == 0 {
			writeErr = errors.New("zero-byte write")
			break
		}
	}
	mode := os.FileMode(0644)
	if expected != nil {
		mode = expected.info.Mode().Perm()
	}
	if writeErr == nil {
		writeErr = file.Chmod(mode)
	}
	if writeErr == nil {
		writeErr = file.Sync()
	}
	writeErr = errors.Join(writeErr, file.Close())
	if writeErr != nil {
		if ctx.Err() != nil {
			return receipt, mutationFailure(contextError(ctx), receipt)
		}
		return receipt, mutationFailure(fileError("prepare file bytes", name, writeErr), receipt)
	}
	if ctx.Err() != nil {
		return receipt, mutationFailure(contextError(ctx), receipt)
	}
	current, err := root.Lstat(temporary)
	if err != nil || !os.SameFile(owned, current) {
		if err != nil {
			return receipt, mutationFailure(fileError("inspect prepared file", temporary, err), receipt)
		}
		return receipt, mutationFailure(failure("FILE_CHANGED", "Prepared file was replaced before commit."), receipt)
	}
	if expected == nil {
		if failed := requireAbsent(root, name); failed != nil {
			return receipt, mutationFailure(failed, receipt)
		}
		// Linking a fully prepared file provides exclusive publication without a check/create race.
		err = root.Link(temporary, name)
	} else {
		if failed := verifySnapshot(ctx, root, name, *expected); failed != nil {
			return receipt, mutationFailure(failed, receipt)
		}
		err = root.Rename(temporary, name)
		if err == nil {
			temporaryPresent = false
		}
	}
	if err != nil {
		return receipt, mutationFailure(fileError("commit file", name, err), receipt)
	}
	receipt.Committed = true
	parent, err := root.OpenFile(filepath.Dir(name), readOpenFlags(), 0)
	if err != nil {
		return receipt, mutationFailure(fileError("open committed directory", name, err), receipt)
	}
	err = errors.Join(parent.Sync(), parent.Close())
	if err != nil {
		return receipt, mutationFailure(fileError("sync committed directory", name, err), receipt)
	}
	return receipt, nil
}

type mutationResult struct {
	Path          string `json:"path"`
	Operation     string `json:"operation"`
	Effect        string `json:"effect"`
	Bytes         int    `json:"bytes"`
	BeforeHash    string `json:"beforeHash,omitempty"`
	AfterHash     string `json:"afterHash"`
	Replacements  int    `json:"replacements,omitempty"`
	MatchStrategy string `json:"matchStrategy,omitempty"`
	commitReceipt
}

type writeArguments struct {
	FilePath     string  `json:"filePath"`
	Content      string  `json:"content"`
	Mode         string  `json:"mode"`
	ExpectedHash *string `json:"expectedHash"`
}

func (t *FileTool) write(ctx context.Context, root *os.Root, arguments string) (any, *ToolError) {
	args := writeArguments{Mode: "create"}
	if failed := decodeArguments(arguments, &args,
		[]string{"filePath", "content", "mode", "expectedHash"}, []string{"filePath", "content"}, maxWriteArguments); failed != nil {
		return nil, failed
	}
	if args.Mode != "create" && args.Mode != "overwrite" && args.Mode != "append" {
		return nil, failure("INVALID_ARGUMENTS", "mode must be create, overwrite or append.")
	}
	if args.Mode == "create" && args.ExpectedHash != nil {
		return nil, failure("INVALID_ARGUMENTS", "expectedHash is not accepted for create.")
	}
	if args.Mode != "create" && (args.ExpectedHash == nil || !validHash(*args.ExpectedHash)) {
		return nil, failure("INVALID_ARGUMENTS", "overwrite and append require a full-file SHA256 expectedHash.")
	}
	name, failed := t.resolve(ctx, root, args.FilePath)
	if failed != nil {
		return nil, failed
	}
	if failed := mutationPath(root, name); failed != nil {
		return nil, failed
	}
	if failed := validateText([]byte(args.Content)); failed != nil {
		return nil, failed
	}
	var expected *fileSnapshot
	var sourceBOM bool
	if args.Mode == "create" {
		if failed := requireAbsent(root, name); failed != nil {
			return nil, failed
		}
	} else {
		snapshot, failed := readSnapshot(ctx, root, name)
		if failed != nil {
			return nil, failed
		}
		if failed := validateText(snapshot.data); failed != nil {
			return nil, failed
		}
		if snapshot.hash != *args.ExpectedHash {
			return nil, failure("FILE_CHANGED", "expectedHash does not match the existing file.")
		}
		_, sourceBOM = splitBOM(snapshot.data)
		expected = &snapshot
	}
	body, inputBOM := splitBOM([]byte(args.Content))
	candidate := withBOM(body, sourceBOM || inputBOM)
	if args.Mode == "append" {
		candidate = append(append([]byte(nil), expected.data...), []byte(args.Content)...)
	}
	if failed := checkFileSize(candidate); failed != nil {
		return nil, failed
	}
	receipt, failed := commitFile(ctx, root, name, candidate, expected)
	result := mutationResult{
		Path: filepath.ToSlash(name), Operation: "created", Effect: "applied",
		Bytes: len(candidate), AfterHash: digest(candidate), commitReceipt: receipt,
	}
	if expected != nil {
		result.Operation, result.BeforeHash = "overwritten", expected.hash
		if args.Mode == "append" {
			result.Operation = "appended"
		}
	}
	observeCommit(ctx, root, name, result.BeforeHash, result.AfterHash, receipt)
	if failed != nil {
		result.Effect = failed.Effect
		failed.Data = result
		return nil, failed
	}
	return result, nil
}

func checkFileSize(data []byte) *ToolError {
	if len(data) > maxFileBytes {
		return failure("RESOURCE_LIMIT", fmt.Sprintf("Prepared file exceeds %d bytes.", maxFileBytes))
	}
	return nil
}
