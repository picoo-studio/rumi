package core

import (
	"archive/zip"
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

type skillRoundTripper func(*http.Request) (*http.Response, error)

func (f skillRoundTripper) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func writeInstallSkill(t *testing.T, name string) string {
	t.Helper()
	source := t.TempDir()
	if err := os.WriteFile(filepath.Join(source, "SKILL.md"), []byte("---\nname: "+name+"\ndescription: test execution\n---\nExecute supplied cases.\n"), 0600); err != nil {
		t.Fatal(err)
	}
	return source
}

func installArguments(source string) string {
	data, _ := json.Marshal(skillInstallParams{Source: source})
	return string(data)
}

func TestSkillInstallHotReloadAcrossSessions(t *testing.T) {
	dir := t.TempDir()
	first, second := newSkillLoader(dir), newSkillLoader(dir)
	source := writeInstallSkill(t, "case-runner")
	if err := os.WriteFile(filepath.Join(source, "setup.sh"), []byte("exit 99\n"), 0700); err != nil {
		t.Fatal(err)
	}
	result, err := first.Execute("install", "", installArguments(source), time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(result, `"scope":"global"`) {
		t.Fatal(result)
	}
	for _, loader := range []*SkillLoader{first, second} {
		list, err := loader.Execute("list", "", "{}", time.Second)
		if err != nil || !strings.Contains(list, "case-runner") {
			t.Fatalf("list = %s, %v", list, err)
		}
		content, err := loader.Execute("load", "", `{"names":["case-runner"]}`, time.Second)
		if err != nil || !strings.Contains(content, "Execute supplied cases.") {
			t.Fatalf("load = %s, %v", content, err)
		}
	}
	mode, err := os.Stat(filepath.Join(dir, "case-runner", "setup.sh"))
	if err != nil || mode.Mode().Perm()&0111 != 0 {
		t.Fatalf("bundled script must not be executable: %v, %v", mode, err)
	}
	if _, err := first.Execute("install", "", installArguments(source), time.Second); err == nil {
		t.Fatal("duplicate install accepted")
	}
}

func TestSkillInstallRejectsInvalidSources(t *testing.T) {
	for _, tc := range []struct {
		name string
		args string
	}{
		{"empty", `{}`},
		{"relative", `{"source":"relative"}`},
		{"url", `{"source":"https://example.com/skill"}`},
		{"traversal", `{"source":"/tmp","subdir":"../escape"}`},
		{"local ref", `{"source":"/tmp","ref":"main"}`},
		{"unknown field", `{"source":"/tmp","run_script":true}`},
		{"private credentials", `{"source":"https://token@github.com/org/repo"}`},
		{"repo query", `{"source":"https://github.com/org/repo?token=secret"}`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			loader := newSkillLoader(t.TempDir())
			if _, err := loader.Execute("install", "", tc.args, time.Second); err == nil {
				t.Fatal("invalid source accepted")
			}
			entries, err := os.ReadDir(loader.path)
			if err != nil || len(entries) != 0 {
				t.Fatalf("failed install left entries: %v, %v", entries, err)
			}
		})
	}
}

func TestSkillInstallRejectsSymlinksAndInvalidMetadata(t *testing.T) {
	for _, name := range []string{"../escape", "bad_name", "valid"} {
		t.Run(name, func(t *testing.T) {
			source := writeInstallSkill(t, name)
			if name == "valid" {
				if err := os.Symlink("/etc/hosts", filepath.Join(source, "linked")); err != nil {
					t.Fatal(err)
				}
			}
			loader := newSkillLoader(t.TempDir())
			if _, err := loader.Execute("install", "", installArguments(source), time.Second); err == nil {
				t.Fatal("invalid skill accepted")
			}
		})
	}
}

func TestSkillInstallCancellationAndConcurrentConflict(t *testing.T) {
	source := writeInstallSkill(t, "concurrent-skill")
	dir := t.TempDir()
	first, second := newSkillLoader(dir), newSkillLoader(dir)
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := first.ExecuteContext(ctx, "install", "", installArguments(source), time.Second); err != context.Canceled {
		t.Fatalf("expected cancellation, got %v", err)
	}
	var wg sync.WaitGroup
	errs := make(chan error, 2)
	for _, loader := range []*SkillLoader{first, second} {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, err := loader.Execute("install", "", installArguments(source), time.Second)
			errs <- err
		}()
	}
	wg.Wait()
	close(errs)
	succeeded := 0
	for err := range errs {
		if err == nil {
			succeeded++
		}
	}
	if succeeded != 1 {
		t.Fatalf("expected exactly one install, got %d", succeeded)
	}
}

func TestSkillRepositoryArchiveValidation(t *testing.T) {
	for _, name := range []string{"repo/skills/case-runner/SKILL.md", "../escape", "/absolute", "repo/../escape", `repo\escape`} {
		t.Run(name, func(t *testing.T) {
			dir := t.TempDir()
			archivePath := filepath.Join(dir, "source.zip")
			file, err := os.Create(archivePath)
			if err != nil {
				t.Fatal(err)
			}

			writer := zip.NewWriter(file)
			entry, err := writer.Create(name)
			if err != nil {
				t.Fatal(err)
			}
			if _, err := entry.Write([]byte("skill")); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			file.Close()
			root, err := extractSkillArchive(context.Background(), archivePath, filepath.Join(dir, "unpacked"))
			if name == "repo/skills/case-runner/SKILL.md" {
				if err != nil {
					t.Fatal(err)
				}
				if content, err := os.ReadFile(filepath.Join(root, "skills/case-runner/SKILL.md")); err != nil || string(content) != "skill" {
					t.Fatalf("unpacked content: %q, %v", content, err)
				}
			} else if err == nil {
				t.Fatal("unsafe archive accepted")
			}
		})
	}
}

func TestSkillInstallGitHubRepository(t *testing.T) {
	var archive bytes.Buffer
	writer := zip.NewWriter(&archive)
	entry, err := writer.Create("repo-main/skills/from-github/SKILL.md")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := entry.Write([]byte("---\nname: from-github\ndescription: remote test\n---\nRun cases.")); err != nil {
		t.Fatal(err)
	}
	if err := writer.Close(); err != nil {
		t.Fatal(err)
	}
	previous := http.DefaultTransport
	t.Cleanup(func() { http.DefaultTransport = previous })
	http.DefaultTransport = skillRoundTripper(func(r *http.Request) (*http.Response, error) {
		if r.URL.String() != "https://codeload.github.com/owner/repo/zip/main" || r.Header.Get("Authorization") != "" {
			t.Fatalf("unexpected archive request %s", r.URL)
		}
		return &http.Response{StatusCode: 200, Body: io.NopCloser(bytes.NewReader(archive.Bytes())), Header: make(http.Header)}, nil
	})
	loader := newSkillLoader(t.TempDir())
	result, err := loader.Execute("install", "", `{"source":"https://github.com/owner/repo","ref":"main","subdir":"skills/from-github"}`, time.Second)
	if err != nil || !strings.Contains(result, `"name":"from-github"`) {
		t.Fatalf("GitHub install: %s, %v", result, err)
	}
}

func TestSkillInstallRejectsOversizeAndContainingSource(t *testing.T) {
	t.Run("oversize", func(t *testing.T) {
		source := writeInstallSkill(t, "oversize")
		file, err := os.Create(filepath.Join(source, "large"))
		if err != nil {
			t.Fatal(err)
		}
		if err := file.Truncate(skillByteLimit + 1); err != nil {
			t.Fatal(err)
		}
		file.Close()
		loader := newSkillLoader(t.TempDir())
		if _, err := loader.Execute("install", "", installArguments(source), time.Second); err == nil || !strings.Contains(err.Error(), "32 MiB") {
			t.Fatalf("oversize source: %v", err)
		}
	})
	t.Run("recursive source", func(t *testing.T) {
		source := writeInstallSkill(t, "recursive")
		loader := newSkillLoader(filepath.Join(source, "skills"))
		if _, err := loader.Execute("install", "", installArguments(source), time.Second); err == nil || !strings.Contains(err.Error(), "cannot contain") {
			t.Fatalf("recursive source: %v", err)
		}
	})
}
