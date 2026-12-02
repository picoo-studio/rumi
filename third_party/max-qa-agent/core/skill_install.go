package core

import (
	"archive/zip"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"net/http"
	"net/url"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"strings"
)

const skillByteLimit = 32 << 20
const skillFileLimit = 2000

var skillNamePattern = regexp.MustCompile(`^[a-z0-9]+(-[a-z0-9]+)*$`)
var githubPartPattern = regexp.MustCompile(`^[A-Za-z0-9_.-]+$`)

type skillInstallParams struct {
	Source string `json:"source"`
	Subdir string `json:"subdir"`
	Ref    string `json:"ref"`
}

func skillRelativePath(value string) bool {
	return value != "" && filepath.IsLocal(value) && !strings.Contains(value, `\`) &&
		!strings.ContainsRune(value, '\x00') &&
		!strings.Contains("/"+value+"/", "/../")
}

func (m *SkillLoader) installSkill(ctx context.Context, arguments string) (string, error) {
	var input skillInstallParams
	decoder := json.NewDecoder(strings.NewReader(arguments))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(&input); err != nil {
		return "", fmt.Errorf("invalid install arguments: %w", err)
	}
	if strings.TrimSpace(input.Source) == "" {
		return "", errors.New("source is required")
	}
	if input.Subdir != "" && !skillRelativePath(input.Subdir) {
		return "", errors.New("subdir must be a relative path without parent traversal")
	}
	if err := os.MkdirAll(m.path, 0700); err != nil {
		return "", fmt.Errorf("create skills directory: %w", err)
	}
	staging, err := os.MkdirTemp(m.path, ".skill-install-")
	if err != nil {
		return "", err
	}
	defer os.RemoveAll(staging)
	staging, err = filepath.Abs(staging)
	if err != nil {
		return "", err
	}
	staging, err = filepath.EvalSymlinks(staging)
	if err != nil {
		return "", err
	}
	source := input.Source
	if strings.HasPrefix(source, "https://") {
		source, err = downloadSkillRepository(ctx, input, staging)
		if err != nil {
			return "", err
		}
	} else {
		if !filepath.IsAbs(source) || input.Ref != "" {
			return "", errors.New("local source must be an absolute directory path; ref is only valid for GitHub")
		}
	}
	if input.Subdir != "" {
		source = filepath.Join(source, input.Subdir)
	}
	// Resolve the requested root once; descendants are copied through a confined root.
	source, err = filepath.EvalSymlinks(source)
	if err != nil {
		return "", fmt.Errorf("resolve skill source: %w", err)
	}
	relativeStaging, err := filepath.Rel(source, staging)
	if err != nil {
		return "", err
	}
	if filepath.IsLocal(relativeStaging) {
		return "", errors.New("skill source cannot contain the global skills staging directory")
	}
	packageDir := filepath.Join(staging, "package")
	if err := copySkillDirectory(ctx, source, packageDir); err != nil {
		return "", err
	}
	content, err := os.ReadFile(filepath.Join(packageDir, "SKILL.md"))
	if err != nil {
		return "", fmt.Errorf("skill source requires SKILL.md: %w", err)
	}
	name, description, err := parseSkillHeader(string(content))
	if err != nil {
		return "", err
	}
	if len(name) > 64 || !skillNamePattern.MatchString(name) {
		return "", errors.New("skill name must be at most 64 lowercase letters/digits separated by single hyphens")
	}
	m.skills = make(map[string]SkillContent)
	gather(m.path, m)
	if _, exists := m.skills[name]; exists {
		return "", fmt.Errorf("skill %q already exists; installation will not overwrite it", name)
	}
	destination := filepath.Join(m.path, name)
	if _, err := os.Lstat(destination); err == nil {
		return "", fmt.Errorf("destination %q already exists", destination)
	} else if !errors.Is(err, os.ErrNotExist) {
		return "", err
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if err := os.Rename(packageDir, destination); err != nil {
		return "", fmt.Errorf("publish skill: %w", err)
	}
	data, err := json.Marshal(map[string]string{
		"status": "installed", "scope": "global", "name": name,
		"description": description, "path": destination, "source": input.Source,
	})
	return string(data), err
}

func copySkillDirectory(ctx context.Context, source, destination string) error {
	root, err := os.OpenRoot(source)
	if err != nil {
		return fmt.Errorf("open skill source: %w", err)
	}
	defer root.Close()
	if err := os.Mkdir(destination, 0700); err != nil {
		return err
	}
	var total int64
	count := 0
	return fs.WalkDir(root.FS(), ".", func(relative string, entry fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if err := ctx.Err(); err != nil {
			return err
		}
		if relative == "." {
			return nil
		}
		if entry.Name() == ".git" {
			if entry.IsDir() {
				return fs.SkipDir
			}
			return nil
		}
		count++
		if count > skillFileLimit {
			return errors.New("skill exceeds 2000 entries")
		}
		target := filepath.Join(destination, filepath.FromSlash(relative))
		if entry.IsDir() {
			return os.Mkdir(target, 0700)
		}
		info, err := entry.Info()
		if err != nil {
			return err
		}
		if !info.Mode().IsRegular() {
			return fmt.Errorf("unsupported skill entry %q: only regular files and directories allowed", relative)
		}
		total += info.Size()
		if total > skillByteLimit {
			return errors.New("skill exceeds 32 MiB")
		}
		input, err := root.Open(relative)
		if err != nil {
			return err
		}
		defer input.Close()
		output, err := os.OpenFile(target, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
		if err != nil {
			return err
		}
		n, copyErr := io.Copy(output, io.LimitReader(input, info.Size()+1))
		closeErr := output.Close()
		if copyErr != nil {
			return copyErr
		}
		if closeErr != nil {
			return closeErr
		}
		if n != info.Size() {
			return fmt.Errorf("source changed while copying %q", relative)
		}
		return nil
	})
}

func downloadSkillRepository(ctx context.Context, input skillInstallParams, staging string) (string, error) {
	u, err := url.Parse(input.Source)
	if err != nil || u.Scheme != "https" || u.Host != "github.com" || u.User != nil || u.RawQuery != "" || u.Fragment != "" {
		return "", errors.New("only public https://github.com/owner/repo URLs are supported")
	}
	parts := strings.Split(strings.Trim(u.Path, "/"), "/")
	if len(parts) != 2 || !githubPartPattern.MatchString(parts[0]) || !githubPartPattern.MatchString(parts[1]) ||
		parts[0] == "." || parts[0] == ".." || parts[1] == "." || parts[1] == ".." {
		return "", errors.New("GitHub source must identify one repository; specify ref and subdir separately")
	}
	ref := input.Ref
	if ref == "" {
		ref = "HEAD"
	}
	endpoint := "https://codeload.github.com/" + parts[0] + "/" + strings.TrimSuffix(parts[1], ".git") + "/zip/" + url.PathEscape(ref)
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return "", err
	}
	client := &http.Client{CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
		return errors.New("repository archive redirects are not allowed")
	}}
	response, err := client.Do(request)
	if err != nil {
		return "", fmt.Errorf("download public repository: %w", err)
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return "", fmt.Errorf("download public repository: HTTP %d", response.StatusCode)
	}
	archivePath := filepath.Join(staging, "source.zip")
	file, err := os.OpenFile(archivePath, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
	if err != nil {
		return "", err
	}
	n, copyErr := io.Copy(file, io.LimitReader(response.Body, skillByteLimit+1))
	closeErr := file.Close()
	if copyErr != nil {
		return "", copyErr
	}
	if closeErr != nil {
		return "", closeErr
	}
	if n > skillByteLimit {
		return "", errors.New("repository download exceeds 32 MiB; use a local skill directory")
	}
	return extractSkillArchive(ctx, archivePath, filepath.Join(staging, "repository"))
}

func extractSkillArchive(ctx context.Context, archivePath, destination string) (string, error) {
	archive, err := zip.OpenReader(archivePath)
	if err != nil {
		return "", err
	}
	defer archive.Close()
	if len(archive.File) > skillFileLimit {
		return "", errors.New("repository archive exceeds 2000 entries; use a local skill directory")
	}
	if err := os.Mkdir(destination, 0700); err != nil {
		return "", err
	}
	var total int64
	top := ""
	for _, entry := range archive.File {
		if err := ctx.Err(); err != nil {
			return "", err
		}
		name := strings.TrimSuffix(entry.Name, "/")
		if !skillRelativePath(name) || path.Clean(name) != name {
			return "", fmt.Errorf("unsafe archive entry %q", entry.Name)
		}
		prefix := strings.SplitN(name, "/", 2)[0]
		if top == "" {
			top = prefix
		}
		if top != prefix {
			return "", errors.New("repository archive must contain one root directory")
		}
		target := filepath.Join(destination, filepath.FromSlash(name))
		if entry.FileInfo().IsDir() {
			if err := os.MkdirAll(target, 0700); err != nil {
				return "", err
			}
			continue
		}
		if !entry.Mode().IsRegular() || entry.UncompressedSize64 > skillByteLimit {
			return "", fmt.Errorf("unsupported or oversized archive entry %q", name)
		}
		total += int64(entry.UncompressedSize64)
		if total > skillByteLimit {
			return "", errors.New("expanded repository exceeds 32 MiB")
		}
		if err := os.MkdirAll(filepath.Dir(target), 0700); err != nil {
			return "", err
		}
		input, err := entry.Open()
		if err != nil {
			return "", err
		}
		output, err := os.OpenFile(target, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0600)
		if err != nil {
			input.Close()
			return "", err
		}
		n, copyErr := io.Copy(output, io.LimitReader(input, int64(entry.UncompressedSize64)+1))
		input.Close()
		closeErr := output.Close()
		if copyErr != nil {
			return "", copyErr
		}
		if closeErr != nil {
			return "", closeErr
		}
		if n != int64(entry.UncompressedSize64) {
			return "", errors.New("archive entry size mismatch")
		}
	}
	if top == "" {
		return "", errors.New("repository archive is empty")
	}
	return filepath.Join(destination, top), nil
}
