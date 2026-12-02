//go:build unix

package extend

import (
	"os"
	"syscall"
)

func readOpenFlags() int { return os.O_RDONLY | syscall.O_NONBLOCK }

func hasMultipleLinks(info os.FileInfo) bool {
	stat, ok := info.Sys().(*syscall.Stat_t)
	return ok && stat.Nlink > 1
}
