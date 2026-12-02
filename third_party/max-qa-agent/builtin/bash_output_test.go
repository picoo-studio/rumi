package builtin

import (
	"encoding/json"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestLimitedOutputPreservesValidUTF8AtTruncation(t *testing.T) {
	output := &limitedOutput{limit: 5}
	if _, err := output.Write([]byte("abcd测")); err != nil {
		t.Fatal(err)
	}
	result := output.String()
	if !utf8.ValidString(result) || !strings.Contains(result, "[output truncated:") {
		t.Fatal("truncated output is not valid UTF-8 or lacks its truncation notice")
	}
	encoded, err := json.Marshal(result)
	if err != nil {
		t.Fatal(err)
	}
	var decoded string
	if err := json.Unmarshal(encoded, &decoded); err != nil || decoded != result {
		t.Fatal("JSON persistence changed the output used for its evidence hash")
	}
}
