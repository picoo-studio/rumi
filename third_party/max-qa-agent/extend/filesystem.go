package extend

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"unicode/utf8"
)

type fileSnapshot struct {
	data []byte
	info os.FileInfo
	hash string
}

func sameVersion(a, b os.FileInfo) bool {
	return os.SameFile(a, b) && a.Size() == b.Size() &&
		a.ModTime().Equal(b.ModTime()) && a.Mode() == b.Mode()
}

func openRegular(root *os.Root, name string) (*os.File, os.FileInfo, *ToolError) {
	info, err := root.Stat(name)
	if err != nil {
		return nil, nil, fileError("inspect", name, err)
	}
	if !info.Mode().IsRegular() {
		return nil, nil, failure("NOT_A_FILE", fmt.Sprintf("%q is not a regular file.", filepath.ToSlash(name)))
	}
	file, err := root.OpenFile(name, readOpenFlags(), 0)
	if err != nil {
		return nil, nil, fileError("open", name, err)
	}
	actual, err := file.Stat()
	if err != nil || !actual.Mode().IsRegular() || !sameVersion(info, actual) {
		closeErr := file.Close()
		if err != nil || closeErr != nil {
			return nil, nil, fileError("inspect opened file", name, errors.Join(err, closeErr))
		}
		return nil, nil, failure("FILE_CHANGED", "File changed while it was being opened.")
	}
	return file, actual, nil
}

func readSnapshot(ctx context.Context, root *os.Root, name string) (snapshot fileSnapshot, failed *ToolError) {
	file, info, failed := openRegular(root, name)
	if failed != nil {
		return fileSnapshot{}, failed
	}
	defer func() {
		if err := file.Close(); err != nil && failed == nil {
			failed = fileError("close", name, err)
		}
	}()
	if info.Size() > maxFileBytes {
		return fileSnapshot{}, failure("RESOURCE_LIMIT", "File exceeds the 20 MiB full-file operation limit.")
	}
	var out bytes.Buffer
	buffer := make([]byte, 32*1024)
	for {
		if ctx.Err() != nil {
			return fileSnapshot{}, contextError(ctx)
		}
		n, err := file.Read(buffer)
		if out.Len()+n > maxFileBytes {
			return fileSnapshot{}, failure("RESOURCE_LIMIT", "File grew beyond the full-file limit.")
		}
		out.Write(buffer[:n])
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return fileSnapshot{}, fileError("read", name, err)
		}
	}
	after, err := file.Stat()
	if err != nil {
		return fileSnapshot{}, fileError("inspect", name, err)
	}
	current, err := root.Stat(name)
	if err != nil {
		return fileSnapshot{}, fileError("inspect current path", name, err)
	}
	if !sameVersion(info, after) || !sameVersion(info, current) {
		return fileSnapshot{}, failure("FILE_CHANGED", "File changed during the read.")
	}
	data := out.Bytes()
	return fileSnapshot{data: data, info: after, hash: digest(data)}, nil
}

func validateText(data []byte) *ToolError {
	if !utf8.Valid(data) {
		return failure("INVALID_ENCODING", "File or content is not valid UTF-8.")
	}
	if bytes.IndexByte(data, 0) >= 0 {
		return failure("UNSUPPORTED_FILE_TYPE", "Binary content containing NUL is not supported.")
	}
	for _, value := range data {
		if value < 0x09 || value > 0x0d && value < 0x20 {
			return failure("UNSUPPORTED_FILE_TYPE", "Binary control characters are not supported.")
		}
	}
	return nil
}

func (t *FileTool) resolve(ctx context.Context, root *os.Root, input string) (string, *ToolError) {
	name, failed := t.relative(input)
	if failed != nil {
		return name, failed
	}
	return resolveName(ctx, root, name)
}

func resolveName(ctx context.Context, root *os.Root, name string) (string, *ToolError) {
	if name == "." {
		return name, nil
	}
	parts := strings.Split(name, string(filepath.Separator))
	for i, part := range parts {
		if ctx.Err() != nil {
			return "", contextError(ctx)
		}
		current := filepath.Join(parts[:i+1]...)
		info, err := root.Lstat(current)
		if errors.Is(err, os.ErrNotExist) {
			break
		}
		if err != nil {
			return "", fileError("inspect path", current, err)
		}
		if i < len(parts)-1 && !info.IsDir() {
			target, err := root.Stat(current)
			if err != nil {
				return "", fileError("inspect path ancestor", current, err)
			}
			if !target.IsDir() {
				return name, nil
			}
		}
		parent := filepath.Dir(current)
		directory, err := root.OpenFile(parent, readOpenFlags(), 0)
		if err != nil {
			return "", fileError("open path parent", parent, err)
		}
		entries, readErr := directory.ReadDir(maxEntries + 1)
		closeErr := directory.Close()
		if readErr != nil && !errors.Is(readErr, io.EOF) || closeErr != nil {
			return "", fileError("read path parent", parent, errors.Join(readErr, closeErr))
		}
		if len(entries) > maxEntries {
			return "", failure("RESOURCE_LIMIT", "Path parent exceeds the 100000-entry limit.")
		}
		exact := false
		for _, entry := range entries {
			if entry.Name() == part {
				exact = true
				break
			}
		}
		if exact {
			continue
		}
		for _, entry := range entries {
			actual, err := root.Lstat(filepath.Join(parent, entry.Name()))
			if err != nil {
				return "", fileError("inspect path spelling", current, err)
			}
			if os.SameFile(info, actual) {
				actualParts := append([]string(nil), parts...)
				actualParts[i] = entry.Name()
				failed := failure("PATH_CASE_MISMATCH", "Path spelling differs from the stored directory entry; use the actual path.")
				failed.Data = map[string]string{"path": filepath.ToSlash(name), "actualPath": filepath.ToSlash(filepath.Join(actualParts...))}
				return "", failed
			}
		}
		return "", failure("FILE_CHANGED", "Path changed while checking its spelling.")
	}
	return name, nil
}

func mutationPath(root *os.Root, name string) *ToolError {
	return checkMutationPath(root, name, false)
}

func checkMutationPath(root *os.Root, name string, allowDirectory bool) *ToolError {
	if name == "." {
		return failure("NOT_A_FILE", "workdir itself cannot be modified.")
	}
	parts := strings.Split(name, string(filepath.Separator))
	for i := range parts {
		current := filepath.Join(parts[:i+1]...)
		info, err := root.Lstat(current)
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		if err != nil {
			return fileError("inspect mutation path", current, err)
		}
		if info.Mode()&os.ModeSymlink != 0 {
			return failure("SYMLINK_NOT_ALLOWED", "Mutation paths must not contain symbolic links.")
		}
		if i < len(parts)-1 && !info.IsDir() {
			return failure("NOT_A_DIRECTORY", "A mutation path ancestor is not a directory.")
		}
		if i == len(parts)-1 && !info.Mode().IsRegular() && !(allowDirectory && info.IsDir()) {
			return failure("NOT_A_FILE", "Mutation target must be a regular file.")
		}
		if i == len(parts)-1 && info.Mode().IsRegular() && hasMultipleLinks(info) {
			return failure("HARDLINK_NOT_ALLOWED", "Mutation of multiply-linked files is not supported.")
		}
	}
	return nil
}

func verifySnapshot(ctx context.Context, root *os.Root, name string, expected fileSnapshot) *ToolError {
	if failed := mutationPath(root, name); failed != nil {
		return failed
	}
	current, failed := readSnapshot(ctx, root, name)
	if failed != nil {
		return failed
	}
	if !sameVersion(expected.info, current.info) || !bytes.Equal(expected.data, current.data) {
		return failure("FILE_CHANGED", "Source bytes or file identity changed before commit.")
	}
	return nil
}

func requireAbsent(root *os.Root, name string) *ToolError {
	if failed := mutationPath(root, name); failed != nil {
		return failed
	}
	if _, err := root.Lstat(name); err == nil {
		return failure("FILE_EXISTS", fmt.Sprintf("Target %q already exists.", filepath.ToSlash(name)))
	} else if !errors.Is(err, os.ErrNotExist) {
		return fileError("inspect target", name, err)
	}
	return nil
}

func splitBOM(data []byte) ([]byte, bool) {
	bom := []byte{0xef, 0xbb, 0xbf}
	return bytes.TrimPrefix(data, bom), bytes.HasPrefix(data, bom)
}

func withBOM(data []byte, bom bool) []byte {
	if !bom {
		return data
	}
	return append([]byte{0xef, 0xbb, 0xbf}, data...)
}

func validHash(value string) bool {
	if len(value) != 64 {
		return false
	}
	for _, char := range value {
		if char < '0' || char > '9' {
			if char < 'a' || char > 'f' {
				return false
			}
		}
	}
	return true
}
