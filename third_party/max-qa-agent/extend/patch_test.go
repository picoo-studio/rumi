package extend

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestPatchHashGuardsAndMoveWithEdits(t *testing.T) {
	tool, dir := testTool(t)
	for name, content := range map[string]string{
		"update.txt": "\ufeffold\r\nstay\r\n", "move.txt": "move old\n", "delete.txt": "delete\n",
	} {
		writeFixture(t, dir, name, content)
	}
	patch := "*** Begin Patch\n*** Add File: added.txt\n+added\n*** Update File: update.txt\n@@\n-old\n+new\n" +
		"*** Update File: move.txt\n*** Move to: moved.txt\n@@\n-move old\n+move new\n*** Delete File: delete.txt\n*** End Patch\n"
	hashes := map[string]string{
		"update.txt": digest([]byte("\ufeffold\r\nstay\r\n")),
		"move.txt":   digest([]byte("move old\n")), "delete.txt": strings.Repeat("0", 64),
	}
	testFailure(t, tool, "apply_patch", map[string]any{"patchText": patch, "expectedHashes": hashes}, "FILE_CHANGED", "none")
	if _, err := os.Stat(filepath.Join(dir, "added.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("patch wrote before checking all hashes")
	}
	assertDisk(t, dir, "update.txt", "\ufeffold\r\nstay\r\n")
	hashes["delete.txt"] = digest([]byte("delete\n"))
	result := testCall[patchResult](t, tool, "apply_patch", map[string]any{"patchText": patch, "expectedHashes": hashes})
	if !result.Complete || len(result.Applied) != 4 || result.Effect != "applied" {
		t.Fatal(result)
	}
	assertDisk(t, dir, "added.txt", "added\n")
	assertDisk(t, dir, "update.txt", "\ufeffnew\r\nstay\r\n")
	assertDisk(t, dir, "moved.txt", "move new\n")
	for _, name := range []string{"delete.txt", "move.txt"} {
		if _, err := os.Stat(filepath.Join(dir, name)); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("%s still exists: %v", name, err)
		}
	}
}

func TestPatchHashArgumentValidation(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "old\n")
	patch := "*** Begin Patch\n*** Update File: text.txt\n@@\n-old\n+new\n*** End Patch"
	for _, hashes := range []any{
		map[string]string{},
		map[string]string{"text.txt": "bad"},
		map[string]string{"text.txt": digest([]byte("old\n")), "extra.txt": strings.Repeat("0", 64)},
		map[string]string{"text.txt": digest([]byte("old\n")), "./text.txt": digest([]byte("old\n"))},
		[]string{"text.txt"},
	} {
		testFailure(t, tool, "apply_patch", map[string]any{"patchText": patch, "expectedHashes": hashes}, "INVALID_ARGUMENTS", "none")
		assertDisk(t, dir, "text.txt", "old\n")
	}
	patchJSON, err := encodeJSON(patch)
	if err != nil {
		t.Fatal(err)
	}
	for _, hashes := range []string{
		`{"text.txt":null}`, `{"text.txt":"` + digest([]byte("old\n")) + `","text.txt":"` + digest([]byte("old\n")) + `"}`,
	} {
		testFailure(t, tool, "apply_patch", `{"patchText":`+string(patchJSON)+`,"expectedHashes":`+hashes+`}`, "INVALID_ARGUMENTS", "none")
	}
	testCall[patchResult](t, tool, "apply_patch", map[string]any{"patchText": patch})
	assertDisk(t, dir, "text.txt", "new\n")
}

func TestPatchDiagnosticsAndAnchorSemantics(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "anchor\nold\n\nend\n")
	for _, sample := range []struct{ patch, message string }{
		{"*** Begin Patch\n*** Update File: text.txt\n@@\n-old\n+new\n\n*** End Patch", "Use one space"},
		{"*** Begin Patch\n*** Add File: added.txt\n+new\n\n*** End Patch", "empty content line as +"},
		{"*** Begin Patch\n*** Update File: text.txt\n@@\n-old\n+new\n*** Move to: moved.txt\n*** End Patch", "before any @@ hunk"},
		{"*** Begin Patch\n*** Moved File: text.txt\n*** End Patch", "Move to must immediately follow"},
	} {
		failed := testFailure(t, tool, "apply_patch", map[string]any{"patchText": sample.patch}, "INVALID_PATCH", "none")
		if !strings.Contains(failed.Message, sample.message) {
			t.Fatalf("diagnostic lacks repair hint: %s", failed.Message)
		}
	}
	testCall[patchResult](t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Update File: text.txt\n@@ anchor\n-old\n+new\n \n end\n*** End Patch",
	})
	assertDisk(t, dir, "text.txt", "anchor\nnew\n\nend\n")
	testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Update File: text.txt\n@@ anchor\n anchor\n-new\n+NEW\n*** End Patch",
	}, "PATCH_CONTEXT_NOT_FOUND", "none")
	testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Delete File: text.txt\n*** Add File: text.txt\n+new\n*** End Patch",
	}, "CONFLICTING_PATHS", "none")
	testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Update File: text.txt\n@@\n-new\n+NEW\n*** End of File\n*** End Patch",
	}, "PATCH_CONTEXT_NOT_FOUND", "none")
}

func TestPatchPartialFailureIsNotRollback(t *testing.T) {
	tool, dir := testTool(t)
	root, err := os.OpenRoot(dir)
	if err != nil {
		t.Fatal(err)
	}

	defer root.Close()
	operations, failed := parsePatch("*** Begin Patch\n*** Add File: first.txt\n+first\n*** Add File: second.txt\n+second\n*** Add File: third.txt\n+third\n*** End Patch")
	if failed != nil {
		t.Fatal(failed)
	}
	plans, failed := tool.preparePatch(context.Background(), root, operations, nil)
	if failed != nil {
		t.Fatal(failed)
	}
	writeFixture(t, dir, "second.txt", "external\n")
	_, failed = executePatch(context.Background(), root, plans)
	if failed == nil || failed.Code != "FILE_EXISTS" || failed.Effect != "partial" {
		t.Fatalf("expected partial failure: %v", failed)
	}
	receipt, ok := failed.Data.(patchResult)
	if !ok || len(receipt.Applied) != 1 || receipt.FailedOperation == nil || receipt.FailedOperation.Index != 2 || len(receipt.Remaining) != 1 {
		t.Fatalf("incomplete partial receipt: %+v", failed.Data)
	}
	assertDisk(t, dir, "first.txt", "first\n")
	assertDisk(t, dir, "second.txt", "external\n")
	if _, err := os.Stat(filepath.Join(dir, "third.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("remaining operation executed")
	}
}

func TestPatchNewAncestorsHaveConsistentSpelling(t *testing.T) {
	tool, dir := testTool(t)
	testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Add File: New/a.txt\n+a\n*** Add File: new/b.txt\n+b\n*** End Patch",
	}, "CONFLICTING_PATHS", "none")
	if _, err := os.Stat(filepath.Join(dir, "New")); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("inconsistent ancestor spelling created a directory")
	}
}

func TestInsertionOnlyHunksRequireExplicitLocation(t *testing.T) {
	for _, sample := range []struct {
		name, original, hunk, want, code string
	}{
		{"anchor", "head\ntwo\nthree\ntail\n", "@@ two\n+X\n", "head\ntwo\nX\nthree\ntail\n", ""},
		{"unlocated", "head\ntwo\nthree\n", "@@\n+X\n", "", "PATCH_CONTEXT_NOT_FOUND"},
		{"explicit_eof", "head\ntwo\nthree\n", "@@\n+X\n*** End of File\n", "head\ntwo\nthree\nX\n", ""},
		{"empty_eof", "", "@@\n+X\n*** End of File\n", "X\n", ""},
		{"empty_unlocated", "", "@@\n+X\n", "", "PATCH_CONTEXT_NOT_FOUND"},
		{"anchor_eof_conflict", "head\ntwo\nthree\n", "@@ two\n+X\n*** End of File\n", "", "PATCH_CONTEXT_NOT_FOUND"},
		{"anchor_at_eof", "head\ntwo\nthree\n", "@@ three\n+X\n*** End of File\n", "head\ntwo\nthree\nX\n", ""},
		{"missing_anchor", "head\ntwo\n", "@@ missing\n+X\n", "", "PATCH_CONTEXT_NOT_FOUND"},
		{"ambiguous_anchor", "head\ntwo\ntwo\n", "@@ two\n+X\n", "", "AMBIGUOUS_MATCH"},
		{"context_before", "head\ntwo\nthree\n", "@@\n+X\n head\n", "X\nhead\ntwo\nthree\n", ""},
		{"context_after_anchor", "head\ntwo\nthree\n", "@@ two\n three\n+X\n", "head\ntwo\nthree\nX\n", ""},
		{"multiple_anchors", "head\ntwo\nthree\ntail\n", "@@ head\n+A\n@@ three\n+B\n", "head\nA\ntwo\nthree\nB\ntail\n", ""},
		{"mixed_endings", "\ufeffhead\ntwo\r\nthree\n", "@@ two\n+X\n", "\ufeffhead\ntwo\r\nX\r\nthree\n", ""},
	} {
		t.Run(sample.name, func(t *testing.T) {
			tool, dir := testTool(t)
			writeFixture(t, dir, "text.txt", sample.original)
			args := map[string]any{"patchText": "*** Begin Patch\n*** Update File: text.txt\n" + sample.hunk + "*** End Patch"}
			if sample.code != "" {
				testFailure(t, tool, "apply_patch", args, sample.code, "none")
				assertDisk(t, dir, "text.txt", sample.original)
			} else {
				testCall[patchResult](t, tool, "apply_patch", args)
				assertDisk(t, dir, "text.txt", sample.want)
			}
		})
	}
}

func TestUnlocatedInsertionFailsWholePreflight(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "text.txt", "head\n")
	testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Add File: added.txt\n+added\n*** Update File: text.txt\n@@\n+X\n*** End Patch",
	}, "PATCH_CONTEXT_NOT_FOUND", "none")
	if _, err := os.Stat(filepath.Join(dir, "added.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("earlier add committed before rejecting unlocated insertion")
	}
	assertDisk(t, dir, "text.txt", "head\n")
}

func TestMoveHeaderDiagnosticsAndPureMove(t *testing.T) {
	tool, dir := testTool(t)
	writeFixture(t, dir, "source.txt", "\ufeffsource\r\n")
	for _, header := range []string{"Move to: target.txt", " Move to: target.txt", " *** Move to: target.txt"} {
		failed := testFailure(t, tool, "apply_patch", map[string]any{
			"patchText": "*** Begin Patch\n*** Update File: source.txt\n" + header + "\n*** End Patch",
		}, "INVALID_PATCH", "none")
		if !strings.Contains(failed.Message, "*** Move to:") {
			t.Fatalf("missing literal move header in diagnostic: %s", failed.Message)
		}
	}
	failed := testFailure(t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Update File: source.txt\n*** Move to: target.txt\n@@\n source\n*** End Patch",
	}, "INVALID_PATCH", "none")
	if !strings.Contains(failed.Message, "omit") {
		t.Fatalf("context-only move needs a repair hint: %s", failed.Message)
	}
	result := testCall[patchResult](t, tool, "apply_patch", map[string]any{
		"patchText": "*** Begin Patch\n*** Update File: source.txt\n*** Move to: target.txt\n*** End Patch",
	})
	if len(result.Applied) != 1 || result.Applied[0].BeforeHash != result.Applied[0].AfterHash ||
		!result.Applied[0].CreatedTarget || !result.Applied[0].RemovedSource {
		t.Fatal(result)
	}
	assertDisk(t, dir, "target.txt", "\ufeffsource\r\n")
	if _, err := os.Stat(filepath.Join(dir, "source.txt")); !errors.Is(err, os.ErrNotExist) {
		t.Fatal("pure move retained the source")
	}
}

func TestPatchDescriptorExplainsExplicitLocations(t *testing.T) {
	tool, _ := testTool(t)
	descriptors, err := tool.Functions()
	if err != nil {
		t.Fatal(err)
	}
	for _, descriptor := range descriptors {
		if descriptor.Name != "apply_patch" {
			continue
		}
		for _, required := range []string{
			"*** Move to: target", "at column 1", "pure moves omit all hunks",
			"insertion-only", "*** End of File",
		} {
			if !strings.Contains(descriptor.Description, required) {
				t.Fatalf("patch descriptor is missing %q", required)
			}
		}
		return
	}
	t.Fatal("apply_patch descriptor is missing")
}
