package core

import (
	"agent/dev"
	"errors"
	"fmt"
	"os"
	"strings"

	"gopkg.in/yaml.v3"
)

func tryCreateSkill(dirContent os.DirEntry, path string) *SkillContent {
	if dirContent.IsDir() && !strings.HasPrefix(dirContent.Name(), ".") {
		indexFile := path + "/" + dirContent.Name() + "/SKILL.md"
		_, err := os.Stat(indexFile)
		if err == nil {
			dev.Log("Found SKILL in " + indexFile)
			// 加载SKILL
			skill := &SkillContent{
				rootDir: path + "/" + dirContent.Name(),
			}
			skillContentData, err := os.ReadFile(indexFile)
			if err != nil {
				dev.Log("Read SKILL.md:", err)
				return nil
			}
			skill.content = string(skillContentData)
			skill.name, skill.description, err = parseSkillHeader(skill.content)
			if err != nil {
				dev.Log("Parse SKILL.md:", indexFile, err)
				return nil
			}
			// skill目录，基于递归采集 dirContent 下所有文件及子目录的路径。
			skill.paths = make([]string, 0)
			gatherPaths(path+"/"+dirContent.Name(), &skill.paths)
			return skill
		}

	}
	return nil
}

func parseSkillHeader(data string) (string, string, error) {
	content := strings.TrimPrefix(data, "\ufeff")
	content = strings.ReplaceAll(content, "\r\n", "\n")
	content = strings.ReplaceAll(content, "\r", "\n")
	lines := strings.Split(content, "\n")
	if lines[0] != "---" {
		return "", "", errors.New("missing opening YAML delimiter")
	}
	for i := 1; i < len(lines); i++ {
		if strings.TrimRight(lines[i], " \t") != "---" {
			continue
		}
		var header struct {
			Name        string `yaml:"name"`
			Description string `yaml:"description"`
		}
		if err := yaml.Unmarshal([]byte(strings.Join(lines[1:i], "\n")+"\n"), &header); err != nil {
			return "", "", fmt.Errorf("invalid YAML header: %w", err)
		}
		if strings.TrimSpace(header.Name) == "" || strings.TrimSpace(header.Description) == "" {
			return "", "", errors.New("YAML header requires name and description")
		}
		return header.Name, header.Description, nil
	}
	return "", "", errors.New("missing closing YAML delimiter")
}

func gatherPaths(path string, paths *[]string) {
	dirContents, err := os.ReadDir(path)
	if err != nil {
		return
	}
	for _, dirContent := range dirContents {
		fullPath := path + "/" + dirContent.Name()
		if dirContent.IsDir() {
			gatherPaths(fullPath, paths)
		} else {
			*paths = append(*paths, fullPath)
		}
	}
}

func gather(path string, m *SkillLoader) {
	dirContents, err := os.ReadDir(path)
	if err != nil {
		return
	}
	for i := 0; i < len(dirContents); i++ {
		dirContent := dirContents[i]
		skill := tryCreateSkill(dirContent, path)
		if skill != nil {
			m.skills[skill.name] = *skill
		}
	}
}
