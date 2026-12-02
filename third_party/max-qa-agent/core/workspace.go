package core

import (
	"os"
	"strings"
)

const SESSION_DIR = "${SESSION_DIR}"

const SESSION_USER_DIR = "${SESSION_USER_DIR}"

type Workspace struct {
	sessionDir     string
	sessionUserDir string
	env            map[string]string
}

func newWorkspace(sessionDir string) *Workspace {
	_, err := os.Stat(sessionDir)
	if os.IsNotExist(err) {
		err := os.Mkdir(sessionDir, 0755)
		if err != nil && !os.IsExist(err) {
			panic(err)
		}
	} else if err != nil {
		panic(err)
	}

	sessionUserDir := sessionDir + "/user"

	_, err = os.Stat(sessionUserDir)
	if os.IsNotExist(err) {
		err := os.Mkdir(sessionUserDir, 0755)
		if err != nil && !os.IsExist(err) {
			panic(err)
		}
	} else if err != nil {
		panic(err)
	}

	return &Workspace{
		sessionDir:     sessionDir,
		sessionUserDir: sessionUserDir,
		env:            make(map[string]string),
	}
}

func (fs *Workspace) SessionDir() string {
	return fs.sessionDir
}

func (fs *Workspace) SessionUserDir() string {
	return fs.sessionUserDir
}

/**
 * 占位路径更换为实际路径
 */
func (fs *Workspace) Encode(input string) string {
	input = strings.ReplaceAll(input, SESSION_DIR, fs.sessionDir)
	input = strings.ReplaceAll(input, SESSION_USER_DIR, fs.sessionUserDir)

	for k, v := range fs.env {
		input = strings.ReplaceAll(input, k, v)
	}

	return input
}

/**
 * 实际路径更换为占位路径
 */
func (fs *Workspace) Decode(output string) string {
	output = strings.ReplaceAll(output, fs.sessionDir, SESSION_DIR)
	output = strings.ReplaceAll(output, fs.sessionUserDir, SESSION_USER_DIR)
	for k, v := range fs.env {
		output = strings.ReplaceAll(output, v, k)
	}
	return output
}

func (fs *Workspace) SetEnv(key, value string) {
	fs.env["${"+key+"}"] = value
}

func (fs *Workspace) GetEnv(key string) string {
	return fs.env["${"+key+"}"]
}
