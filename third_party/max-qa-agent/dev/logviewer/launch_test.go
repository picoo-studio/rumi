package logviewer

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestLaunchScriptWorkingDirectoryArgumentsAndExitCode(t *testing.T) {
	root, err := filepath.Abs("../..")
	if err != nil {
		t.Fatal(err)
	}
	script := filepath.Join(root, "dev", "logviewer.sh")
	info, err := os.Stat(script)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode()&0111 == 0 {
		t.Fatal("launch script must be executable")
	}
	bin := t.TempDir()
	fakeGo := "#!/bin/sh\nprintf '%s\\n' \"$PWD\" \"$@\"\nexit \"${VIEWER_TEST_EXIT:-0}\"\n"
	if err := os.WriteFile(filepath.Join(bin, "go"), []byte(fakeGo), 0755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	content, err := os.ReadFile(script)
	if err != nil {
		t.Fatal(err)
	}
	spacedRoot := filepath.Join(t.TempDir(), "project with spaces")
	if err := os.MkdirAll(filepath.Join(spacedRoot, "dev"), 0755); err != nil {
		t.Fatal(err)
	}
	spacedScript := filepath.Join(spacedRoot, "dev", "logviewer.sh")
	if err := os.WriteFile(spacedScript, content, 0755); err != nil {
		t.Fatal(err)
	}
	for _, tt := range []struct {
		script string
		root   string
	}{
		{script, root}, {spacedScript, spacedRoot},
	} {
		cmd := exec.Command(tt.script, "-root", "logs with spaces", "-addr", "127.0.0.1:9000")
		cmd.Dir = t.TempDir()
		output, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("launch script: %v: %s", err, output)
		}
		want := strings.Join([]string{tt.root, "run", "./dev/cmd/logviewer", "-root", "logs with spaces", "-addr", "127.0.0.1:9000", ""}, "\n")
		if string(output) != want {
			t.Fatalf("cwd/arguments changed: got %q, want %q", output, want)
		}
	}
	cmd := exec.Command(script)
	cmd.Dir = t.TempDir()
	cmd.Env = append(os.Environ(), "VIEWER_TEST_EXIT=7")
	if err := cmd.Run(); err == nil {
		t.Fatal("script must propagate the Go command's failure")
	} else if exit, ok := err.(*exec.ExitError); !ok || exit.ExitCode() != 7 {
		t.Fatalf("wrong exit status: %v", err)
	}
}
