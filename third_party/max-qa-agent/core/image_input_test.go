package core

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/openai/openai-go/v3"
)

func TestAddUserImagesBuildsChatAndResponsesInputs(t *testing.T) {
	workspace := newWorkspace(t.TempDir())
	png, err := base64.StdEncoding.DecodeString("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l9sAAAAASUVORK5CYII=")
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(workspace.SessionUserDir(), "pasted.png"), png, 0600); err != nil {
		t.Fatal(err)
	}
	text := "What is in this picture?\n\n<workspace-context>\n{\"attachments\":[\"${SESSION_USER_DIR}/pasted.png\"]}\n</workspace-context>"
	original := openai.ChatCompletionMessageParamUnion{
		OfUser: &openai.ChatCompletionUserMessageParam{
			Content: openai.ChatCompletionUserMessageParamContentUnion{OfString: openai.String(text)},
		},
	}
	client := &ModelClient{workspace: workspace}
	message, err := client.addUserImages(original)
	if err != nil {
		t.Fatal(err)
	}
	if original.OfUser.Content.OfString.Value != text {
		t.Fatal("image processing changed the persisted history message")
	}
	parts := message.OfUser.Content.OfArrayOfContentParts
	if len(parts) != 2 || parts[0].GetText() == nil || *parts[0].GetText() != text || parts[1].GetImageURL() == nil {
		t.Fatalf("unexpected Chat Completions content parts: %#v", parts)
	}
	imageURL := parts[1].GetImageURL().URL
	if !strings.HasPrefix(imageURL, "data:image/png;base64,") {
		t.Fatalf("unexpected inline image URL: %q", imageURL)
	}

	responseItems, err := client.responsesInput(MessageEntry{}, message)
	if err != nil {
		t.Fatal(err)
	}
	if len(responseItems) != 1 {
		t.Fatalf("Responses input items = %d, want 1", len(responseItems))
	}
	raw, err := responseItems[0].MarshalJSON()
	if err != nil {
		t.Fatal(err)
	}
	var responseMessage struct {
		Content []struct {
			Type     string `json:"type"`
			ImageURL string `json:"image_url"`
		} `json:"content"`
	}
	if err := json.Unmarshal(raw, &responseMessage); err != nil {
		t.Fatal(err)
	}
	if len(responseMessage.Content) != 2 || responseMessage.Content[0].Type != "input_text" ||
		responseMessage.Content[1].Type != "input_image" || responseMessage.Content[1].ImageURL != imageURL {
		t.Fatalf("unexpected Responses API content: %s", raw)
	}
}

func TestAddUserImagesRejectsInvalidImageData(t *testing.T) {
	workspace := newWorkspace(t.TempDir())
	if err := os.WriteFile(filepath.Join(workspace.SessionUserDir(), "pasted.png"), []byte("not an image"), 0600); err != nil {
		t.Fatal(err)
	}
	message := openai.ChatCompletionMessageParamUnion{
		OfUser: &openai.ChatCompletionUserMessageParam{
			Content: openai.ChatCompletionUserMessageParamContentUnion{OfString: openai.String(
				"Describe this\n\n<workspace-context>\n{\"attachments\":[\"${SESSION_USER_DIR}/pasted.png\"]}\n</workspace-context>",
			)},
		},
	}
	_, err := (&ModelClient{workspace: workspace}).addUserImages(message)
	if err == nil || !strings.Contains(err.Error(), "not a supported image") {
		t.Fatalf("error = %v, want invalid image error", err)
	}
}

func TestChatSessionSendsPastedImageToModel(t *testing.T) {
	png, err := base64.StdEncoding.DecodeString("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l9sAAAAASUVORK5CYII=")
	if err != nil {
		t.Fatal(err)
	}
	requestChecked := false
	model := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var request struct {
			Messages []struct {
				Content json.RawMessage `json:"content"`
			} `json:"messages"`
		}
		if err := json.NewDecoder(r.Body).Decode(&request); err != nil {
			t.Errorf("decode model request: %v", err)
			http.Error(w, "invalid request", http.StatusBadRequest)
			return
		}
		var parts []struct {
			Type     string `json:"type"`
			ImageURL struct {
				URL string `json:"url"`
			} `json:"image_url"`
		}
		content := json.RawMessage(nil)
		if len(request.Messages) > 0 {
			content = request.Messages[len(request.Messages)-1].Content
		}
		if len(content) == 0 || json.Unmarshal(content, &parts) != nil ||
			len(parts) != 2 || parts[1].Type != "image_url" ||
			!strings.HasPrefix(parts[1].ImageURL.URL, "data:image/png;base64,") {
			t.Errorf("model request does not contain pasted image: %s", content)
			http.Error(w, "image missing", http.StatusBadRequest)
			return
		}
		requestChecked = true
		w.Header().Set("Content-Type", "text/event-stream")
		fmt.Fprintln(w, `data: {"id":"reply","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"I can see the image"},"finish_reason":null}]}`)
		fmt.Fprintln(w)
		fmt.Fprintln(w, `data: {"id":"reply","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}`)
		fmt.Fprintln(w)
		fmt.Fprintln(w, "data: [DONE]")
		fmt.Fprintln(w)
	}))
	defer model.Close()

	session := NewSession(t.TempDir(), Config{
		Module: ModelConfig{BaseUrl: model.URL, Models: []string{"test-model"}, IsChatModel: true},
	}, nil, nil)
	defer session.Close()
	if err := os.WriteFile(filepath.Join(session.Workspace().SessionUserDir(), "pasted.png"), png, 0600); err != nil {
		t.Fatal(err)
	}
	input := "Describe this picture.\n\n<workspace-context>\n{\"attachments\":[\"${SESSION_USER_DIR}/pasted.png\"]}\n</workspace-context>"
	response, err := session.Post(input, "test-model", nil)
	if err != nil {
		t.Fatal(err)
	}
	if !requestChecked || len(response.Choices) == 0 || response.Choices[0].Message.Content != "I can see the image" {
		t.Fatalf("image request checked=%t, response=%+v", requestChecked, response.Choices)
	}
	history, err := json.Marshal(session.HistoryMessage())
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(history), "data:image/") {
		t.Fatal("image data was persisted in chat history")
	}
}
