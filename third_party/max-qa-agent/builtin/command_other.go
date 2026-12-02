//go:build !unix

package builtin

import "os/exec"

func configureCommandCancellation(cmd *exec.Cmd) {}
