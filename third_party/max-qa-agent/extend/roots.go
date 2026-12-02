package extend

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
)

type fileRoot struct {
	workdir  string
	inputDir string
	rootInfo os.FileInfo
}

func newFileRoot(directory string) (fileRoot, error) {
	if directory == "" {
		return fileRoot{}, failure("INVALID_ARGUMENTS", "Root directory is required.")
	}
	absolute, err := filepath.Abs(directory)
	if err != nil {
		return fileRoot{}, fileError("resolve root", directory, err)
	}
	canonical, err := filepath.EvalSymlinks(absolute)
	if err != nil {
		return fileRoot{}, fileError("resolve root", directory, err)
	}
	info, err := os.Stat(canonical)
	if err != nil {
		return fileRoot{}, fileError("inspect root", canonical, err)
	}
	if !info.IsDir() {
		return fileRoot{}, failure("NOT_A_DIRECTORY", "Root must be an existing directory.")
	}
	root, err := os.OpenRoot(canonical)
	if err != nil {
		return fileRoot{}, fileError("open root", canonical, err)
	}
	info, statErr := root.Stat(".")
	closeErr := root.Close()
	if statErr != nil || closeErr != nil {
		return fileRoot{}, fileError("inspect/close root", canonical, errors.Join(statErr, closeErr))
	}
	if !info.IsDir() {
		return fileRoot{}, failure("NOT_A_DIRECTORY", "Root must be an existing directory.")
	}
	return fileRoot{workdir: canonical, inputDir: absolute, rootInfo: info}, nil
}

func (r fileRoot) contains(name string) (string, bool) {
	if !filepath.IsAbs(name) {
		return "", false
	}
	relative, failed := r.relative(name)
	return relative, failed == nil
}

func (t *FileTool) readOnlyRoot(input string) (fileRoot, string, bool) {
	var selected fileRoot
	var name string
	for _, candidate := range t.readOnly {
		if relative, inside := candidate.contains(input); inside &&
			(selected.workdir == "" || len(candidate.workdir) > len(selected.workdir)) {
			selected, name = candidate, relative
		}
	}
	return selected, name, selected.workdir != ""
}

type readAccess struct {
	root     *os.Root
	name     string
	external bool
}

func (a readAccess) display(name string) string {
	if a.external {
		return filepath.ToSlash(filepath.Join(a.root.Name(), name))
	}
	return filepath.ToSlash(name)
}

func (a readAccess) finish(value any, failed *ToolError, mutation bool) *ToolError {
	if !a.external {
		return failed
	}
	if failed != nil {
		failed.Message = fmt.Sprintf("In read-only root %q: %s", a.root.Name(), failed.Message)
	}
	if err := a.root.Close(); err != nil {
		closed := fileError("close read-only root", a.root.Name(), err)
		if failed != nil {
			closed.Effect, closed.Data = failed.Effect, map[string]any{"previousError": failed}
		} else if mutation {
			closed.Effect, closed.Data = "applied", value
		}
		return closed
	}
	return failed
}

func (t *FileTool) openReadAccess(ctx context.Context, workroot *os.Root, input string) (readAccess, *ToolError) {
	name, failed := t.fileRoot.relative(input)
	if failed == nil {
		name, failed = resolveName(ctx, workroot, name)
		return readAccess{root: workroot, name: name}, failed
	}
	if failed.Code != "PATH_OUTSIDE_WORKDIR" || !filepath.IsAbs(input) {
		return readAccess{}, failed
	}
	selected, name, allowed := t.readOnlyRoot(input)
	if !allowed {
		failed := failure("PATH_OUTSIDE_WORKDIR", "Path is outside workdir and all configured read-only roots. Changing to a relative path will not grant access. Stop this lookup and request an authorized session-local copy or an explicitly configured read-only root; do not bypass the boundary with shell.")
		failed.Data = map[string]any{"retryable": false, "path": input, "workdir": t.workdir}
		return readAccess{}, failed
	}
	root, err := os.OpenRoot(selected.workdir)
	if err != nil {
		return readAccess{}, fileError("open read-only root", selected.workdir, err)
	}
	access := readAccess{root: root, name: name, external: true}
	info, err := root.Stat(".")
	if err != nil {
		return readAccess{}, access.finish(nil, fileError("inspect read-only root", selected.workdir, err), false)
	}
	if !os.SameFile(info, selected.rootInfo) {
		return readAccess{}, access.finish(nil, failure("READ_ONLY_ROOT_CHANGED", "Read-only root was replaced; construct a new FileTool explicitly."), false)
	}
	access.name, failed = resolveName(ctx, root, name)
	if failed != nil {
		if failed.Code == "PATH_CASE_MISMATCH" {
			if paths, ok := failed.Data.(map[string]string); ok {
				paths["path"] = access.display(paths["path"])
				paths["actualPath"] = access.display(paths["actualPath"])
			}
		}
		return readAccess{}, access.finish(nil, failed, false)
	}
	return access, nil
}

func (t *FileTool) resultPath(root *os.Root, name string) string {
	return (readAccess{root: root, external: root.Name() != t.workdir}).display(name)
}
