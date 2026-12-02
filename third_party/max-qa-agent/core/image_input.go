package core

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"strings"

	"github.com/openai/openai-go/v3"
)

const (
	maxImageInputBytes      = 10 << 20
	maxImageInputTotalBytes = 20 << 20
	workspaceContextMarker  = "\n\n<workspace-context>\n"
	workspaceContextEnd     = "\n</workspace-context>"
)

func (mc *ModelClient) addUserImages(message openai.ChatCompletionMessageParamUnion) (openai.ChatCompletionMessageParamUnion, error) {
	if message.OfUser == nil || message.OfUser.Content.OfString.Value == "" {
		return message, nil
	}
	content := message.OfUser.Content.OfString.Value
	index := strings.LastIndex(content, workspaceContextMarker)
	if index < 0 || !strings.HasSuffix(content, workspaceContextEnd) {
		return message, nil
	}
	var workspaceContext struct {
		Attachments []string `json:"attachments"`
	}
	raw := content[index+len(workspaceContextMarker) : len(content)-len(workspaceContextEnd)]
	if err := json.Unmarshal([]byte(raw), &workspaceContext); err != nil {
		return message, fmt.Errorf("decode workspace image references: %w", err)
	}

	root, err := os.OpenRoot(mc.workspace.SessionUserDir())
	if err != nil {
		return message, fmt.Errorf("open session image directory: %w", err)
	}
	defer root.Close()

	parts := []openai.ChatCompletionContentPartUnionParam{openai.TextContentPart(content)}
	totalBytes := 0
	for _, reference := range workspaceContext.Attachments {
		path, ok := strings.CutPrefix(reference, SESSION_USER_DIR+"/")
		if !ok || !isSupportedImagePath(path) {
			continue
		}
		if !filepath.IsLocal(path) || strings.ContainsRune(path, 0) {
			return message, fmt.Errorf("invalid image attachment path %q", reference)
		}
		file, err := root.Open(path)
		if err != nil {
			return message, fmt.Errorf("open image attachment %q: %w", path, err)
		}
		info, statErr := file.Stat()
		if statErr != nil {
			file.Close()
			return message, fmt.Errorf("inspect image attachment %q: %w", path, statErr)
		}
		if !info.Mode().IsRegular() {
			file.Close()
			return message, fmt.Errorf("image attachment %q is not a regular file", path)
		}
		if info.Size() > maxImageInputBytes || totalBytes+int(info.Size()) > maxImageInputTotalBytes {
			file.Close()
			return message, fmt.Errorf("image attachments exceed the %d MiB per-image or %d MiB total limit", maxImageInputBytes>>20, maxImageInputTotalBytes>>20)
		}
		data, readErr := io.ReadAll(io.LimitReader(file, maxImageInputBytes+1))
		closeErr := file.Close()
		if err := errors.Join(readErr, closeErr); err != nil {
			return message, fmt.Errorf("read image attachment %q: %w", path, err)
		}
		if len(data) > maxImageInputBytes {
			return message, fmt.Errorf("image attachment %q exceeds the %d MiB limit", path, maxImageInputBytes>>20)
		}
		contentType := http.DetectContentType(data)
		mediaType, _, err := mime.ParseMediaType(contentType)
		if err != nil || !strings.HasPrefix(mediaType, "image/") {
			return message, fmt.Errorf("attachment %q has an image extension but is not a supported image", path)
		}
		totalBytes += len(data)
		dataURL := "data:" + mediaType + ";base64," + base64.StdEncoding.EncodeToString(data)
		parts = append(parts, openai.ImageContentPart(openai.ChatCompletionContentPartImageImageURLParam{
			URL: dataURL, Detail: "auto",
		}))
	}
	if len(parts) == 1 {
		return message, nil
	}
	userMessage := *message.OfUser
	userMessage.Content = openai.ChatCompletionUserMessageParamContentUnion{
		OfArrayOfContentParts: parts,
	}
	message.OfUser = &userMessage
	return message, nil
}

func isSupportedImagePath(path string) bool {
	switch strings.ToLower(filepath.Ext(path)) {
	case ".jpg", ".jpeg", ".png", ".gif", ".webp":
		return true
	default:
		return false
	}
}
