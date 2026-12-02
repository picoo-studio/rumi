package builtin

import (
	"agent/core"
	"agent/dev"
	"context"
	"encoding/json"
	"io"
	"os"
	"os/exec"
	"time"
)

type BuildTool struct {
	toolManager *core.ToolManager
}

func (buildTool *BuildTool) Functions() ([]core.ToolDescriptor, error) {
	return []core.ToolDescriptor{
		{
			Name:        "build",
			Description: "Build an Android release APK from sourcePath and save it to productPath. sourcePath must be an existing directory; productPath must be the destination APK file path.",
			InputSchema: map[string]any{
				"type": "object",
				"properties": map[string]any{
					"sourcePath": map[string]any{
						"type":        "string",
						"description": "Path to the directory containing the source files to build.",
					},
					"productPath": map[string]any{
						"type":        "string",
						"description": "Destination file path for the generated release APK.",
					},
				},
				"required":             []string{"sourcePath", "productPath"},
				"additionalProperties": false,
			},
			SideEffect: true,
		},
	}, nil
}

func (buildTool *BuildTool) NameSpace() string {
	return "build"
}

func (buildTool *BuildTool) Close() {
}

type BuildParams struct {
	SourcePath  string `json:"sourcePath"`
	ProductPath string `json:"productPath"`
}

func copyDir(dst, src string) error {
	entries, err := os.ReadDir(src)
	if err != nil {
		return err
	}
	for _, entry := range entries {
		srcPath := src + "/" + entry.Name()
		dstPath := dst + "/" + entry.Name()
		if entry.IsDir() {
			if err := os.MkdirAll(dstPath, os.ModePerm); err != nil {
				return err
			}
			if err := copyDir(dstPath, srcPath); err != nil {
				return err
			}
		} else {
			srcFile, err := os.Open(srcPath)
			if err != nil {
				return err
			}
			defer srcFile.Close()

			dstFile, err := os.Create(dstPath)
			if err != nil {
				return err
			}
			defer dstFile.Close()

			if _, err := io.Copy(dstFile, srcFile); err != nil {
				return err
			}
		}
	}
	return nil
}

func (buildTool *BuildTool) Execute(action, callId, arguments string, timeout time.Duration) (string, error) {
	return buildTool.ExecuteContext(context.Background(), action, callId, arguments, timeout)
}

func (buildTool *BuildTool) ExecuteContext(ctx context.Context, action, callId, arguments string, timeout time.Duration) (string, error) {
	if "build" == action {
		if err := ctx.Err(); err != nil {
			return "build cancelled", err
		}
		var params BuildParams
		if err := json.Unmarshal([]byte(arguments), &params); err != nil {
			return "build failed", err
		}
		sourceOutputPath := "/Users/sm2251/develop/project/WebstormProjects/max-builder/build-data"
		os.RemoveAll(sourceOutputPath)
		os.MkdirAll(sourceOutputPath, os.ModePerm)
		// 把 SourcePath 下的所有文件复制到 sourceOutputPath
		copyDir(sourceOutputPath, params.SourcePath)
		if err := ctx.Err(); err != nil {
			return "build cancelled", err
		}

		rr := maxbuilder(ctx)
		if rr != nil {
			return "build failed", rr
		}
		err := elephant(ctx)
		if err != nil {
			return "build failed", err
		}
		srcFile, err := os.Open("/Users/sm2251/develop/project/AndroidStudioProjects/Elephant/app/build/outputs/apk/release/app-release.apk")
		if err != nil {
			return "build failed", err
		}
		defer srcFile.Close()

		dstFile, err := os.Create(params.ProductPath)
		if err != nil {
			return "build failed", err
		}
		defer dstFile.Close()

		_, err = io.Copy(dstFile, srcFile)
		if err != nil {
			return "build failed", err
		}

		return "build executed product path: " + params.ProductPath, nil
	}

	return "", nil
}

func maxbuilder(ctx context.Context) error {
	output := &limitedOutput{limit: maxOutputBytes}
	cmd := exec.CommandContext(ctx, "pnpm", "run", "build", "-t=app", "--profiler")
	cmd.Dir = "/Users/sm2251/develop/project/WebstormProjects/max-builder"
	cmd.Stdout = output
	cmd.Stderr = output
	err := cmd.Run()
	result := output.String()
	if err != nil {
		dev.Log(result)
		return err
	}
	dev.Log("max builder build success")
	return nil
}

func elephant(ctx context.Context) error {
	output := &limitedOutput{limit: maxOutputBytes}
	cmd := exec.CommandContext(ctx, "/Users/sm2251/develop/project/AndroidStudioProjects/Elephant/gradlew", "assembleRelease")
	cmd.Dir = "/Users/sm2251/develop/project/AndroidStudioProjects/Elephant"
	cmd.Stdout = output
	cmd.Stderr = output
	err := cmd.Run()
	result := output.String()
	if err != nil {
		dev.Log(result)
		return err
	}

	dev.Log("elephant build success")
	return nil
}

func NewBuildTool(toolManager *core.ToolManager) *BuildTool {
	return &BuildTool{
		toolManager: toolManager,
	}
}
